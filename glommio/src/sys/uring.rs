//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use alloc::alloc::Layout;
use log::warn;
use nix::poll::PollFlags;
use rlimit::Resource;
use std::{
    cell::{Cell, OnceCell, Ref, RefCell, RefMut},
    collections::VecDeque,
    convert::TryFrom,
    fmt,
    future::Future,
    io,
    ops::Range,
    os::{
        fd::{AsRawFd, BorrowedFd, OwnedFd},
        unix::io::RawFd,
    },
    panic,
    pin::Pin,
    ptr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use io_uring::{cqueue, opcode, squeue, types, CompletionStatus, IoUring};

use crate::{
    free_list::{FreeList, Idx},
    sys::{
        self,
        blocking::{BlockingThreadOp, BlockingThreadPool},
        dma_buffer::{BufferStorage, DmaBuffer},
        DirectIo, EnqueuedSource, EnqueuedStatus, EventFdBuffer, InnerSource, IoBuffer,
        PinnedTimespec, PollableStatus, Source, SourceType, TimeoutSpec,
    },
    GlommioError, IoRequirements, IoStats, ReactorErrorKind, RingIoStats, TaskQueueHandle,
};
use ahash::AHashMap;
use buddy_alloc::buddy_alloc::{BuddyAlloc, BuddyAllocParam};
use nix::sys::socket::{MsgFlags, SockFlag};
use smallvec::SmallVec;

#[allow(dead_code)]
#[derive(Debug)]
enum UringOpDescriptor {
    PollAdd(PollFlags),
    PollAddMulti(u32),
    PollRemove(*const u8),
    Cancel(u64),
    Write(*const u8, usize, u64),
    WriteFixed(*const u8, usize, u64, u32),
    ReadFixed(u64, usize),
    Read(u64, usize),
    Open(*const u8, libc::c_int, u32),
    Close,
    FDataSync,
    Connect,
    LinkTimeout(*const crate::sys::KernelTimespec),
    Accept,
    Fallocate(u64, u64, libc::c_int),
    StatxFd,
    Timeout(*const crate::sys::KernelTimespec, u32),
    TimeoutAbs(*const crate::sys::KernelTimespec, u32),
    TimeoutRemove(u64),
    SockSend(*const u8, usize, i32),
    SockSendMsg(i32),
    SockRecv(usize, i32),
    SockRecvInto(i32),
    /// The bool is whether to bundle: one completion for everything the
    /// socket holds, over as many buffers as that takes. The request's
    /// length is left at zero on purpose: a length on a multishot receive
    /// is a per-shot cap, and the kernel then maps that many bytes of
    /// buffers for every shot however little arrives, which drained a small
    /// pool on the first byte.
    RecvMulti(bool),
    SockRecvMsg(usize, i32),
    Rename(*const u8, *const u8),
    Remove(*const u8),
    CreateDir(*const u8, u32),
    Truncate(u64),
    Nop,
}

#[derive(Debug)]
pub(crate) struct UringDescriptor {
    fd: RawFd,
    flags: squeue::Flags,
    user_data: u64,
    args: UringOpDescriptor,
}

pub(crate) struct UringBufferAllocator {
    data: ptr::NonNull<u8>,
    size: usize,
    allocator: RefCell<BuddyAlloc>,
    layout: Layout,
    uring_buffer_id: Cell<Option<u32>>,
}

impl fmt::Debug for UringBufferAllocator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringBufferAllocator")
            .field("data", &self.data)
            .finish()
    }
}

impl UringBufferAllocator {
    fn new(size: usize) -> Self {
        let layout = Layout::from_size_align(size, 4096).unwrap();
        let (data, allocator) = unsafe {
            let data = alloc::alloc::alloc_zeroed(layout);
            let data = std::ptr::NonNull::new(data).unwrap();
            let allocator = BuddyAlloc::new(BuddyAllocParam::new_with_zero_filled(
                data.as_ptr(),
                layout.size(),
                layout.align(),
            ));
            (data, RefCell::new(allocator))
        };

        UringBufferAllocator {
            data,
            size,
            allocator,
            layout,
            uring_buffer_id: Cell::new(None),
        }
    }

    fn activate_registered_buffers(&self, idx: u32) {
        self.uring_buffer_id.set(Some(idx))
    }

    fn free(&self, ptr: ptr::NonNull<u8>) {
        let mut allocator = self.allocator.borrow_mut();
        allocator.free(ptr.as_ptr());
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.size) }
    }

    /// Takes the buffer from the pool, or from the heap once the pool is out
    /// of room. The heap allocates nothing for zero bytes, so an empty buffer
    /// takes one and is trimmed back, as the pool's smallest block is.
    fn new_buffer(self: &Rc<Self>, size: usize) -> Option<DmaBuffer> {
        let mut alloc = self.allocator.borrow_mut();
        match ptr::NonNull::new(alloc.malloc(size)) {
            Some(data) => {
                let ub = UringBuffer {
                    allocator: self.clone(),
                    data,
                    uring_buffer_id: self.uring_buffer_id.get(),
                };
                Some(DmaBuffer::with_storage(size, BufferStorage::Uring(ub)))
            }
            None => DmaBuffer::new(size.max(1)).map(|mut buffer| {
                buffer.trim_to_size(size);
                buffer
            }),
        }
    }
}

impl Drop for UringBufferAllocator {
    fn drop(&mut self) {
        unsafe {
            alloc::alloc::dealloc(self.data.as_ptr(), self.layout);
        }
    }
}

pub(crate) struct UringBuffer {
    allocator: Rc<UringBufferAllocator>,
    data: ptr::NonNull<u8>,
    uring_buffer_id: Option<u32>,
}

impl fmt::Debug for UringBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringBuffer")
            .field("data", &self.data)
            .field("uring_buffer_id", &self.uring_buffer_id)
            .finish()
    }
}

impl UringBuffer {
    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.data.as_ptr()
    }

    pub(crate) fn uring_buffer_id(&self) -> Option<u32> {
        self.uring_buffer_id
    }

    pub(crate) fn is_from(&self, pool: &UringBufferAllocator) -> bool {
        ptr::eq(&*self.allocator, pool)
    }
}

impl Drop for UringBuffer {
    fn drop(&mut self) {
        let ptr = self.data;
        self.allocator.free(ptr);
    }
}

/// The opcodes glommio cannot run without.
static GLOMMIO_URING_OPS: &[(&str, u8)] = &[
    ("NOP", io_uring::opcode::Nop::CODE),
    ("READV", io_uring::opcode::Readv::CODE),
    ("WRITEV", io_uring::opcode::Writev::CODE),
    ("FSYNC", io_uring::opcode::Fsync::CODE),
    ("READ_FIXED", io_uring::opcode::ReadFixed::CODE),
    ("WRITE_FIXED", io_uring::opcode::WriteFixed::CODE),
    ("POLL_ADD", io_uring::opcode::PollAdd::CODE),
    ("POLL_REMOVE", io_uring::opcode::PollRemove::CODE),
    ("SENDMSG", io_uring::opcode::SendMsg::CODE),
    ("RECVMSG", io_uring::opcode::RecvMsg::CODE),
    ("TIMEOUT", io_uring::opcode::Timeout::CODE),
    ("TIMEOUT_REMOVE", io_uring::opcode::TimeoutRemove::CODE),
    ("ACCEPT", io_uring::opcode::Accept::CODE),
    ("LINK_TIMEOUT", io_uring::opcode::LinkTimeout::CODE),
    ("CONNECT", io_uring::opcode::Connect::CODE),
    ("FALLOCATE", io_uring::opcode::Fallocate::CODE),
    ("OPENAT", io_uring::opcode::OpenAt::CODE),
    ("CLOSE", io_uring::opcode::Close::CODE),
    ("STATX", io_uring::opcode::Statx::CODE),
    ("READ", io_uring::opcode::Read::CODE),
    ("WRITE", io_uring::opcode::Write::CODE),
    ("SEND", io_uring::opcode::Send::CODE),
    ("RECV", io_uring::opcode::Recv::CODE),
    ("ASYNC_CANCEL", io_uring::opcode::AsyncCancel::CODE),
];

/// Why this kernel cannot run glommio.
#[derive(Debug)]
pub(crate) enum UringUnsupported {
    /// `io_uring_setup` itself failed.
    SetupFailed(io::Error),
    /// The ring was created, but registering a probe against it failed.
    ProbeFailed(io::Error),
    /// The ring works and some opcodes glommio submits are missing.
    MissingOps(Vec<&'static str>),
}

impl fmt::Display for UringUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UringUnsupported::SetupFailed(err) => {
                write!(f, "failed to create an io_uring: {err}")?;
                match err.raw_os_error() {
                    Some(libc::ENOSYS) => write!(
                        f,
                        ". The kernel does not implement io_uring at all; glommio's supported \
                         minimum is 5.8"
                    ),
                    Some(libc::EPERM) => {
                        write!(
                            f,
                            ". io_uring is present but not permitted for this process"
                        )?;
                        match io_uring_disabled() {
                            Some(1) => write!(
                                f,
                                ", because kernel.io_uring_disabled=1 restricts it to processes \
                                 with CAP_SYS_ADMIN"
                            ),
                            Some(2) => {
                                write!(f, ", because kernel.io_uring_disabled=2 disables it")
                            }
                            _ => write!(
                                f,
                                ". A seccomp policy blocking io_uring_setup is the usual cause; \
                                 container runtimes often ship one"
                            ),
                        }
                    }
                    _ => Ok(()),
                }
            }
            UringUnsupported::ProbeFailed(err) => {
                write!(f, "failed to register a probe against io_uring: {err}")
            }
            UringUnsupported::MissingOps(ops) => write!(
                f,
                "the kernel's io_uring is missing operations glommio submits: {}. glommio's \
                 supported minimum is 5.8",
                ops.iter()
                    .map(|op| format!("IORING_OP_{op}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Reads `kernel.io_uring_disabled`, which RHEL 9 and other distributions use
/// to restrict io_uring independently of the kernel version. Absent on kernels
/// older than 6.6 and on distributions that did not backport it.
fn io_uring_disabled() -> Option<u8> {
    std::fs::read_to_string("/proc/sys/kernel/io_uring_disabled")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Opcodes glommio uses when the kernel has them and works around when it does
/// not.
///
/// Separate from [`GLOMMIO_URING_OPS`] because a missing one of these is not a
/// reason to refuse to run: the operation goes to the blocking pool instead,
/// which is where all of them went before. Keeping them out of the required
/// list is what lets the documented 5.8 floor stay where it is while kernels
/// that have these skip a thread boundary.
static GLOMMIO_OPTIONAL_URING_OPS: &[(&str, u8)] = &[
    ("RENAMEAT", io_uring::opcode::RenameAt::CODE),
    ("UNLINKAT", io_uring::opcode::UnlinkAt::CODE),
    ("MKDIRAT", io_uring::opcode::MkDirAt::CODE),
    ("FTRUNCATE", io_uring::opcode::Ftruncate::CODE),
];

lazy_static! {
    /// Which of [`GLOMMIO_OPTIONAL_URING_OPS`] this kernel has.
    ///
    /// Probed once. The answer is a property of the kernel rather than of a
    /// ring, so every executor in the process shares it.
    static ref OPTIONAL_OPS: Vec<u8> = probe_optional_operations();
}

/// Names the optional opcodes an operator has told us not to use.
///
/// `GLOMMIO_DISABLE_URING_OPS=UNLINKAT,MKDIRAT` sends those two back to the
/// blocking pool on a kernel that supports them. It exists so the fallback is
/// reachable on a machine where everything probes clean, which is every
/// machine the fallback most needs testing on, and so an operator who finds a
/// kernel where one of these misbehaves can back it out without a new build.
fn disabled_by_environment() -> Vec<String> {
    std::env::var("GLOMMIO_DISABLE_URING_OPS")
        .map(|value| {
            value
                .split(',')
                .map(|name| name.trim().to_ascii_uppercase())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn probe_optional_operations() -> Vec<u8> {
    let Ok(ring) = io_uring::IoUring::new(1) else {
        return Vec::new();
    };
    let mut probe = io_uring::Probe::new();
    if ring.submitter().register_probe(&mut probe).is_err() {
        return Vec::new();
    }

    let disabled = disabled_by_environment();
    GLOMMIO_OPTIONAL_URING_OPS
        .iter()
        .filter(|(name, opcode)| {
            probe.is_supported(*opcode) && !disabled.iter().any(|off| off == name)
        })
        .map(|(_, opcode)| *opcode)
        .collect()
}

/// Whether an optional opcode can be submitted on this kernel.
pub(crate) fn supports_optional_op(opcode: u8) -> bool {
    OPTIONAL_OPS.contains(&opcode)
}

const POLL_MULTI_UNKNOWN: u8 = 0;
const POLL_MULTI_UNSUPPORTED: u8 = 1;
const POLL_MULTI_SUPPORTED: u8 = 2;

static POLL_MULTI_SUPPORT: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(POLL_MULTI_UNKNOWN);
static POLL_MULTI_PROBE_LOCK: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Probes once per process whether this kernel accepts `IORING_POLL_ADD_MULTI`
/// (Linux 5.13+), avoiding lazy creation of an unused fourth `socket_ring` on
/// older kernels (5.8–5.12).
///
/// Transient setup failures (`EMFILE`, `ENFILE`, `ENOMEM`) back off briefly
/// without caching a permanent verdict so a later call can retry once pressure
/// clears without hammering the kernel on every read. Concurrent first callers
/// serialize on `POLL_MULTI_PROBE_LOCK` so N executors do not create N
/// simultaneous probe rings.
fn supports_poll_multi() -> bool {
    use std::sync::atomic::Ordering;

    const TRANSIENT_BACKOFF: Duration = Duration::from_secs(1);

    match POLL_MULTI_SUPPORT.load(Ordering::Acquire) {
        POLL_MULTI_SUPPORTED => return true,
        POLL_MULTI_UNSUPPORTED => return false,
        _ => {}
    }

    let mut retry_after = POLL_MULTI_PROBE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    match POLL_MULTI_SUPPORT.load(Ordering::Acquire) {
        POLL_MULTI_SUPPORTED => return true,
        POLL_MULTI_UNSUPPORTED => return false,
        _ => {}
    }
    if retry_after.is_some_and(|until| Instant::now() < until) {
        return false;
    }

    if disabled_by_environment()
        .iter()
        .any(|off| off == "POLL_ADD_MULTI")
    {
        POLL_MULTI_SUPPORT.store(POLL_MULTI_UNSUPPORTED, Ordering::Release);
        return false;
    }

    let Ok(efd) = nix::sys::eventfd::EventFd::from_value_and_flags(
        1,
        nix::sys::eventfd::EfdFlags::EFD_CLOEXEC,
    ) else {
        *retry_after = Some(Instant::now() + TRANSIENT_BACKOFF);
        return false;
    };

    let mut ring = match IoUring::new(2) {
        Ok(ring) => ring,
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
            ) =>
        {
            *retry_after = Some(Instant::now() + TRANSIENT_BACKOFF);
            return false;
        }
        Err(_) => {
            POLL_MULTI_SUPPORT.store(POLL_MULTI_UNSUPPORTED, Ordering::Release);
            return false;
        }
    };

    let entry = opcode::PollAdd::new(types::Fd(efd.as_raw_fd()), libc::POLLIN as u32)
        .multi(true)
        .build()
        .user_data(1);
    // SAFETY: `PollAdd` references no user-space buffers, `ring` is local and
    // exclusively owned, and `ring` is dropped before `efd` closes.
    unsafe {
        if ring.submission().push(&entry).is_err() {
            drop(ring);
            *retry_after = Some(Instant::now() + TRANSIENT_BACKOFF);
            return false;
        }
    }
    loop {
        match ring.submit() {
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                drop(ring);
                *retry_after = Some(Instant::now() + TRANSIENT_BACKOFF);
                return false;
            }
        }
    }
    let cqe = ring.completion().next();
    let supported = match cqe {
        Some(cqe) if cqe.result() >= 0 && cqueue::more(cqe.flags()) => true,
        Some(cqe) if cqe.result() >= 0 || cqe.result() == -libc::EINVAL => false,
        _ => {
            drop(ring);
            *retry_after = Some(Instant::now() + TRANSIENT_BACKOFF);
            return false;
        }
    };
    drop(ring);
    drop(efd);
    *retry_after = None;
    POLL_MULTI_SUPPORT.store(
        if supported {
            POLL_MULTI_SUPPORTED
        } else {
            POLL_MULTI_UNSUPPORTED
        },
        Ordering::Release,
    );
    supported
}

/// A duplicate of `fd` for an operation queued on the blocking pool, which
/// may run after the caller has closed the original. Taken while the caller
/// still holds the file, so it names the same one.
fn pool_descriptor(fd: RawFd) -> io::Result<OwnedFd> {
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
}

/// Checks the kernel implements every opcode glommio submits.
fn check_supported_operations(ops: &[(&'static str, u8)]) -> Result<(), UringUnsupported> {
    #[cfg(test)]
    if let Some(err) = sys::test_support::take_ring_setup_failure() {
        return Err(UringUnsupported::SetupFailed(err));
    }
    let ring = io_uring::IoUring::new(1).map_err(UringUnsupported::SetupFailed)?;

    let mut probe = io_uring::Probe::new();
    ring.submitter()
        .register_probe(&mut probe)
        .map_err(UringUnsupported::ProbeFailed)?;

    let missing: Vec<_> = ops
        .iter()
        .filter(|(_, opcode)| !probe.is_supported(*opcode))
        .map(|(name, _)| *name)
        .collect();

    if missing.is_empty() {
        Ok(())
    } else {
        Err(UringUnsupported::MissingOps(missing))
    }
}

lazy_static! {
    /// The probe's verdict, once one has been reached. `None` means it has not
    /// been, which is not the same as "not tried yet" -- see below.
    static ref IO_URING_SUPPORT: std::sync::Mutex<Option<Result<(), String>>> =
        std::sync::Mutex::new(None);
}

/// Whether the probe might succeed if we tried again.
fn is_transient(err: &UringUnsupported) -> bool {
    match err {
        UringUnsupported::SetupFailed(err) | UringUnsupported::ProbeFailed(err) => matches!(
            err.raw_os_error(),
            Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::ENOMEM)
        ),
        UringUnsupported::MissingOps(_) => false,
    }
}

/// Returns `Err` describing why this kernel cannot run glommio.
///
/// Cached once per process, but only a definitive answer: a probe that failed
/// for want of a descriptor is tried again.
///
/// A probe refused for memory keeps that kind rather than `Unsupported`, so
/// the reactor can tell a spent memlock limit apart.
///
/// A poisoned lock here carries no state worth protecting: the value behind
/// it is a cached verdict, and a panicking prober leaves it untouched.
pub(crate) fn check_uring_support() -> io::Result<()> {
    let unsupported = |reason: String| io::Error::new(io::ErrorKind::Unsupported, reason);
    let mut cached = IO_URING_SUPPORT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(verdict) = cached.as_ref() {
        return verdict.clone().map_err(unsupported);
    }

    match check_supported_operations(GLOMMIO_URING_OPS) {
        Ok(()) => {
            *cached = Some(Ok(()));
            Ok(())
        }
        Err(UringUnsupported::SetupFailed(err)) if err.kind() == io::ErrorKind::OutOfMemory => Err(
            io::Error::new(err.kind(), UringUnsupported::SetupFailed(err).to_string()),
        ),
        Err(err) => {
            let reason = err.to_string();
            if !is_transient(&err) {
                *cached = Some(Err(reason.clone()));
            }
            Err(unsupported(reason))
        }
    }
}

/// Builds the submission queue entry for one descriptor.
///
/// # Safety invariants for callers pushing the returned entry
///
/// Every pointer encoded into the returned SQE remains live with valid
/// provenance until the kernel can no longer access it:
/// - Regular request buffers and kernel-accessed payload structs (`Connect`,
///   `SockSendMsg`, `SockRecvMsg`, `ForeignNotifier`, `Statx`, `NativePath`,
///   `DmaBuffer`, `OwnedRxBuf`, `Timeout`) live in heap-pinned or `'static`
///   allocations independent of `RefCell<InnerSource>` borrows, owned by a
///   `Source` that `SourceMap` keeps alive until its completion CQE is reaped
///   (or ring teardown drops all `IoUring` instances strictly before
///   `SourceMap`). `Accept` passes null address and length pointers because
///   listeners only consume the accepted descriptor.
/// - `LinkTimeout` timespec pointers belong to a `PinnedTimespec`
///   (`Rc<KernelTimespec>`) that `SourceMap` keeps alive under its tagged
///   `LINK_TIMEOUT_USER_DATA_BIT` `user_data` until the `LinkTimeout`'s own
///   CQE is reaped (or ring teardown), independent of the linked `Source`.
///
/// # Safety
///
/// The `unsafe { storage.prepare(buf_ptr, len) }` call inside the
/// `UringOpDescriptor::SockRecvMsg` arm is sound because the preceding
/// `assert!(slot.is_none())` and `RecvMsgStorage::prepare`'s own
/// single-preparation assertion guarantee this `SourceType::SockRecvMsg` has
/// not yet been submitted to the kernel; when `len == 0`, `storage.prepare`
/// configures zero iovecs and touches no buffer pointer, and when `len > 0`,
/// storing `buf` into `*slot = Some(buf)` inside the `Source` retained by
/// `SourceMap` keeps `(buf_ptr, len)` live for kernel writes until CQE
/// retirement (or ring teardown).
///
/// # Notes
///
/// * For `LinkTimeout` and `Timeout`, the timespec is borrowed, not copied:
///   it has to outlive the SQE, and lives in a heap-pinned or `'static`
///   allocation independent of `RefCell<InnerSource>` borrows. Same layout as
///   `__kernel_timespec`, asserted in `sys/mod.rs`.
fn fill_sqe<F>(
    op: &UringDescriptor,
    buffer_allocation: F,
    source_map: &mut SourceMap,
) -> squeue::Entry
where
    F: FnOnce(usize) -> Option<DmaBuffer>,
{
    let mut user_data = op.user_data;
    let mut flags = op.flags;
    let fd = types::Fd(op.fd);

    let entry = match op.args {
        UringOpDescriptor::PollAdd(events) => opcode::PollAdd::new(fd, events.bits() as _).build(),
        UringOpDescriptor::PollAddMulti(events) => {
            opcode::PollAdd::new(fd, events).multi(true).build()
        }
        UringOpDescriptor::PollRemove(to_remove) => {
            user_data = 0;
            opcode::PollRemove::new(to_remove as u64).build()
        }
        UringOpDescriptor::Cancel(to_remove) => {
            user_data = 0;
            opcode::AsyncCancel::new(to_remove).build()
        }
        UringOpDescriptor::Write(ptr, len, pos) => opcode::Write::new(fd, ptr, entry_len(len))
            .offset(pos)
            .build(),
        UringOpDescriptor::Read(pos, len) => {
            source_map.peek_source_mut(from_user_data(op.user_data), |mut x| {
                match &mut x.source_type {
                    SourceType::ForeignNotifier(buf, _) => {
                        opcode::Read::new(fd, buf.as_mut_ptr(), 8)
                            .offset(pos)
                            .build()
                    }
                    SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), slot) => {
                        let mut buf = buffer_allocation(len).expect("Buffer allocation failed");
                        let entry = opcode::Read::new(fd, buf.as_mut_ptr(), len as u32)
                            .offset(pos)
                            .build();
                        assert!(
                            slot.is_none(),
                            "if you have a buffer here, that very likely means you are \
                                 reusing the source; the kernel knows about that buffer \
                                 already, and will write to it, so this can only be called \
                                 if there is no buffer attached to it"
                        );
                        *slot = Some(IoBuffer::DmaSink(buf));
                        entry
                    }
                    _ => unreachable!("Expected Read source type"),
                }
            })
        }
        UringOpDescriptor::Open(path, flags, mode) => {
            opcode::OpenAt::new(fd, path as *const libc::c_char)
                .flags(flags)
                .mode(mode)
                .build()
        }
        UringOpDescriptor::Rename(old, new) => opcode::RenameAt::new(
            types::Fd(libc::AT_FDCWD),
            old as *const libc::c_char,
            types::Fd(libc::AT_FDCWD),
            new as *const libc::c_char,
        )
        .build(),
        UringOpDescriptor::Remove(path) => {
            opcode::UnlinkAt::new(types::Fd(libc::AT_FDCWD), path as *const libc::c_char).build()
        }
        UringOpDescriptor::Truncate(len) => opcode::Ftruncate::new(fd, len).build(),
        UringOpDescriptor::CreateDir(path, mode) => {
            opcode::MkDirAt::new(types::Fd(libc::AT_FDCWD), path as *const libc::c_char)
                .mode(mode)
                .build()
        }
        UringOpDescriptor::FDataSync => opcode::Fsync::new(fd)
            .flags(types::FsyncFlags::DATASYNC)
            .build(),
        UringOpDescriptor::Connect => {
            source_map.peek_source_mut(from_user_data(op.user_data), |src| match &src.source_type {
                SourceType::Connect(_, addr) => {
                    let (ptr, len) = addr.as_raw_parts();
                    opcode::Connect::new(fd, ptr, len).build()
                }
                _ => unreachable!("Expected Connect source type"),
            })
        }
        UringOpDescriptor::LinkTimeout(timespec) => {
            opcode::LinkTimeout::new(timespec as *const types::Timespec).build()
        }
        UringOpDescriptor::Accept => opcode::Accept::new(fd, ptr::null_mut(), ptr::null_mut())
            .flags(SockFlag::SOCK_CLOEXEC.bits())
            .build(),
        UringOpDescriptor::Fallocate(offset, size, flags) => opcode::Fallocate::new(fd, size)
            .offset(offset)
            .mode(flags)
            .build(),
        UringOpDescriptor::StatxFd => {
            const EMPTY_PATH: &[u8] = b"\0";
            /// Not defined by the libc crate for musl targets. 0 in the
            /// kernel UAPI (`linux/stat.h`): do whatever stat() does.
            const AT_STATX_SYNC_AS_STAT: libc::c_int = 0;
            let flags = AT_STATX_SYNC_AS_STAT | libc::AT_NO_AUTOMOUNT | libc::AT_EMPTY_PATH;
            source_map.peek_source_mut(from_user_data(op.user_data), |src| match &src.source_type {
                SourceType::Statx(storage) => opcode::Statx::new(
                    fd,
                    EMPTY_PATH.as_ptr() as *const libc::c_char,
                    storage.as_mut_ptr() as *mut types::statx,
                )
                .flags(flags)
                .mask(0x7ff)
                .build(),
                _ => unreachable!("Expected Statx source type"),
            })
        }
        UringOpDescriptor::Timeout(timespec, events) => {
            opcode::Timeout::new(timespec as *const types::Timespec)
                .count(events)
                .build()
        }
        UringOpDescriptor::TimeoutAbs(timespec, events) => {
            opcode::Timeout::new(timespec as *const types::Timespec)
                .count(events)
                .flags(types::TimeoutFlags::ABS)
                .build()
        }
        UringOpDescriptor::TimeoutRemove(timer) => opcode::TimeoutRemove::new(timer).build(),
        UringOpDescriptor::Close => opcode::Close::new(fd).build(),
        UringOpDescriptor::ReadFixed(pos, len) => {
            let mut buf = buffer_allocation(len).expect("Buffer allocation failed");
            source_map.peek_source_mut(from_user_data(op.user_data), |mut src| {
                match &mut src.source_type {
                    SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), slot) => {
                        let entry = opcode::Read::new(fd, buf.as_mut_ptr(), len as u32)
                            .offset(pos)
                            .build();
                        *slot = Some(IoBuffer::DmaSink(buf));
                        entry
                    }
                    SourceType::Read(_, slot) => {
                        let entry = match buf.uring_buffer_id() {
                            None => opcode::Read::new(fd, buf.as_mut_ptr(), len as u32)
                                .offset(pos)
                                .build(),
                            Some(idx) => {
                                opcode::ReadFixed::new(fd, buf.as_mut_ptr(), len as u32, idx as u16)
                                    .offset(pos)
                                    .build()
                            }
                        };
                        *slot = Some(IoBuffer::DmaSink(buf));
                        entry
                    }
                    _ => unreachable!(),
                }
            })
        }
        UringOpDescriptor::WriteFixed(ptr, len, pos, buf_index) => {
            opcode::WriteFixed::new(fd, ptr, entry_len(len), buf_index as u16)
                .offset(pos)
                .build()
        }
        UringOpDescriptor::SockSend(ptr, len, flags) => opcode::Send::new(fd, ptr, entry_len(len))
            .flags(flags)
            .build(),
        UringOpDescriptor::SockSendMsg(flags) => {
            source_map.peek_source_mut(from_user_data(op.user_data), |src| match &src.source_type {
                SourceType::SockSendMsg(storage) => {
                    opcode::SendMsg::new(fd, storage.as_msghdr_ptr())
                        .flags(flags as u32)
                        .build()
                }
                _ => unreachable!("Expected SockSendMsg source type"),
            })
        }
        UringOpDescriptor::SockRecvInto(flags) => {
            source_map.peek_source_mut(from_user_data(op.user_data), |mut src| {
                match &mut src.source_type {
                    SourceType::SockRecvInto(slot) => {
                        let buffer = slot
                            .as_mut()
                            .expect("a SockRecvInto source without its buffer");
                        opcode::Recv::new(fd, buffer.as_mut_ptr(), entry_len(buffer.len()))
                            .flags(flags)
                            .build()
                    }
                    _ => unreachable!(),
                }
            })
        }
        UringOpDescriptor::RecvMulti(bundle) => {
            flags |= squeue::Flags::BUFFER_SELECT;
            if bundle {
                opcode::RecvMultiBundle::new(fd, RECV_BUFFER_GROUP).build()
            } else {
                opcode::RecvMulti::new(fd, RECV_BUFFER_GROUP).build()
            }
        }
        UringOpDescriptor::SockRecv(len, flags) => {
            let len = len.min(MAX_RW_COUNT);
            let mut buf = if len == 0 {
                None
            } else {
                Some(DmaBuffer::new(len).expect("failed to allocate buffer"))
            };
            let buf_ptr = buf.as_mut().map_or(ptr::null_mut(), DmaBuffer::as_mut_ptr);
            let entry = opcode::Recv::new(fd, buf_ptr, entry_len(len))
                .flags(flags)
                .build();
            source_map.peek_source_mut(from_user_data(op.user_data), |mut src| {
                match &mut src.source_type {
                    SourceType::SockRecv(slot) => {
                        assert!(
                            slot.is_none(),
                            "SockRecv source already has a receive buffer attached"
                        );
                        *slot = buf;
                    }
                    _ => unreachable!(),
                };
            });
            entry
        }
        UringOpDescriptor::SockRecvMsg(len, flags) => {
            let len = len.min(MAX_RW_COUNT);
            let mut buf = if len == 0 {
                None
            } else {
                Some(DmaBuffer::new(len).expect("failed to allocate buffer"))
            };
            source_map.peek_source_mut(from_user_data(op.user_data), |mut src| {
                match &mut src.source_type {
                    SourceType::SockRecvMsg(slot, storage) => {
                        assert!(
                            slot.is_none(),
                            "SockRecvMsg source already has a receive buffer attached"
                        );
                        let buf_ptr = buf.as_mut().map_or(ptr::null_mut(), DmaBuffer::as_mut_ptr);
                        let hdr = unsafe { storage.prepare(buf_ptr, len) };
                        let entry = opcode::RecvMsg::new(fd, hdr).flags(flags as u32).build();
                        *slot = buf;
                        entry
                    }
                    _ => unreachable!("Expected SockRecvMsg source type"),
                }
            })
        }
        UringOpDescriptor::Nop => opcode::Nop::new().build(),
    };

    entry.user_data(user_data).flags(flags)
}

/// Turns a raw CQE result into an `io::Result`. io_uring reports failure as a
/// negative errno in the completion, not through errno.
fn completion_result(res: i32) -> io::Result<usize> {
    if res >= 0 {
        Ok(res as usize)
    } else {
        Err(io::Error::from_raw_os_error(-res))
    }
}

/// [`completion_result`], with `ECANCELED` converted to `ETIMEDOUT`, so a
/// request its linked timeout cancelled reports as timed out. Only for a
/// request submitted with a linked timeout: any other cancellation keeps the
/// kernel's `ECANCELED`, since the completion does not say why the kernel
/// cancelled it, and a request that had no timeout did not time out. Those
/// include a multishot receive the throttle cancelled, and work io-wq could
/// not find a worker for.
fn transmute_error(res: i32) -> io::Result<usize> {
    completion_result(res).map_err(|x: io::Error| {
        if let Some(libc::ECANCELED) = x.raw_os_error() {
            io::Error::from_raw_os_error(libc::ETIMEDOUT)
        } else {
            x
        }
    })
}

fn record_stats<Ring: UringCommon>(
    ring: &mut Ring,
    src: &mut InnerSource,
    res: &io::Result<usize>,
) {
    if records_latency(src) {
        src.wakers.fulfilled_at = Some(Instant::now());
    }
    if let Some(fulfilled) = src.stats_collection.and_then(|x| x.fulfilled) {
        fulfilled(res, ring.io_stats_mut(), 1);
        if let Some(handle) = src.task_queue {
            fulfilled(res, ring.io_stats_for_task_queue_mut(handle), 1);
        }
    }
}

/// Find the next complete chain of events from the queue.
/// Returns None if the queue is empty.
fn peek_one_chain(queue: &VecDeque<UringDescriptor>, ring_size: usize) -> Option<Range<usize>> {
    if queue.is_empty() {
        return None;
    }
    let chain = queue
        .iter()
        .take(ring_size)
        .position(|sqe| {
            !sqe.flags
                .intersects(squeue::Flags::IO_LINK | squeue::Flags::IO_HARDLINK)
        })
        .expect("Unterminated SQE link chain or submission queue overflow");
    Some(0..chain + 1)
}

/// Whether this source's timestamps will ever be read.
///
/// `queued_at`, `submitted_at` and `fulfilled_at` exist to be subtracted from
/// each other in `Source::consume_result`, and only when a latency collection
/// function is installed -- which `record_io_latencies` does, off by default.
/// Taking the three clock readings regardless costs every I/O three
/// `clock_gettime` calls for fields nobody looks at.
///
/// This is why `submit_event_chain` carries its reading as an `Option`: a
/// chain whose sources all answer `false` here never reads the clock at all.
fn records_latency(src: &InnerSource) -> bool {
    src.stats_collection.and_then(|x| x.latency).is_some()
}

/// Counts queued submission descriptors that [`extract_one_chain`] will
/// actually submit, skipping `Canceled` sources, any linked descriptors
/// (such as `LinkTimeout` or a throughput timer's linked `eventfd` write)
/// trailing them in the same chain, and persistent `PollAddMulti` readiness
/// polls that do not represent saturating throughput I/O.
fn count_live_submissions(
    submissions: &VecDeque<UringDescriptor>,
    source_map: &SourceMap,
) -> usize {
    let mut live = 0usize;
    let mut chain_cancelled = false;
    for op in submissions {
        let linked = op
            .flags
            .intersects(squeue::Flags::IO_LINK | squeue::Flags::IO_HARDLINK);
        if !chain_cancelled {
            if matches!(op.args, UringOpDescriptor::PollAddMulti(_)) {
            } else if op.user_data > 0 && !is_link_timeout_user_data(op.user_data) {
                let id = from_user_data(op.user_data);
                let is_canceled = source_map.get(id).is_none_or(|src| {
                    matches!(
                        src.borrow().enqueued.as_ref().map(|e| e.status),
                        Some(EnqueuedStatus::Canceled) | None
                    )
                });
                if is_canceled {
                    chain_cancelled = true;
                } else {
                    live += 1;
                }
            } else {
                live += 1;
            }
        }
        if !linked {
            chain_cancelled = false;
        }
    }
    live
}

/// Extract a chain of events from the queue.
///
/// Whatever follows a cancelled operation in its chain goes with it: a link
/// timeout has no operation left to bound (and its `SourceMap`-owned
/// `PinnedTimespec` is released immediately here), and the eventfd write
/// behind a throughput timer would fire with no timer to wait for.
fn extract_one_chain(
    source_map: &mut SourceMap,
    queue: &mut VecDeque<UringDescriptor>,
    chain: Range<usize>,
    now: &mut Option<Instant>,
) -> SmallVec<[UringDescriptor; 1]> {
    let mut cancelled = false;
    queue
        .drain(chain)
        .filter(move |op| {
            if cancelled {
                debug_assert!(
                    op.user_data == 0 || is_link_timeout_user_data(op.user_data),
                    "a source linked behind a cancelled one"
                );
                if is_link_timeout_user_data(op.user_data) {
                    source_map.remove_link_timeout(op.user_data);
                }
                return false;
            }
            if op.user_data > 0 && !is_link_timeout_user_data(op.user_data) {
                let id = from_user_data(op.user_data);
                let status = source_map.peek_source_mut(id, |mut x| {
                    if records_latency(&x) {
                        x.wakers.submitted_at = Some(*now.get_or_insert_with(Instant::now));
                    }
                    let current = x.enqueued.as_mut().expect("bug");
                    match current.status {
                        EnqueuedStatus::Enqueued => {
                            current.status = EnqueuedStatus::Dispatched;
                            EnqueuedStatus::Dispatched
                        }
                        EnqueuedStatus::Canceled => EnqueuedStatus::Canceled,
                        _ => unreachable!(),
                    }
                });
                if status == EnqueuedStatus::Canceled {
                    source_map.consume_source(id);
                    cancelled = true;
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Submit the next complete chain of events from the queue if available.
///
/// A linked chain is only meaningful whole -- half of one is a link timeout
/// with no operation to guard. Bails if it doesn't fit and lets the caller
/// flush first.
///
/// # Safety
///
/// The `sq.push` inside the unsafe block is sound because:
/// - Regular request buffers belong to sources `SourceMap` keeps alive until
///   their completion CQE is reaped (or ring teardown drops all `IoUring`
///   instances strictly before `SourceMap`).
/// - `LinkTimeout` timespec pointers belong to `PinnedTimespec`
///   (`Rc<KernelTimespec>`) handles retained directly in
///   `SourceMap::link_timeouts` until the `LinkTimeout`'s own CQE is reaped
///   (or ring teardown), so even a partial `io_uring_enter` under kernel OOM
///   that splits the linked pair cannot free the timespec before the kernel
///   prepares the stranded `LinkTimeout` SQE.
/// - The capacity check above ensures `sq.push` cannot fail.
fn submit_event_chain(
    source_map: &mut SourceMap,
    ring: &mut IoUring,
    allocator: Rc<UringBufferAllocator>,
    queue: &mut VecDeque<UringDescriptor>,
    ring_size: usize,
    mut persistent_in_kernel: Option<&mut usize>,
) -> Option<bool> {
    let mut now = None;

    while let Some(chain) = peek_one_chain(queue, ring_size) {
        let mut sq = ring.submission();
        if sq.capacity() - sq.len() < chain.len() {
            return None;
        }

        let ops = extract_one_chain(source_map, queue, chain, &mut now);
        if ops.is_empty() {
            continue;
        }

        for op in ops {
            let is_poll_multi = matches!(op.args, UringOpDescriptor::PollAddMulti(_));
            let allocator = allocator.clone();
            let entry = fill_sqe(&op, move |size| allocator.new_buffer(size), source_map);
            unsafe {
                sq.push(&entry)
                    .expect("chain was checked to fit in the submission queue");
            }
            if is_poll_multi {
                if let Some(count) = persistent_in_kernel.as_deref_mut() {
                    *count += 1;
                }
            }
        }
        return Some(true);
    }
    Some(false)
}

/// What one completion did: the waiters to wake (deferred when reaping inside
/// `Drop`), whether it was the source's last (which retires the source and
/// frees its ring slot), whether the retired source was a persistent multishot
/// poll, and whether a multishot receive whose waiting reader was woken needs a
/// deferred throttle recheck at the start of the next socket-ring pass.
struct Processed {
    waiters: super::TakenWaiters,
    retired: bool,
    was_poll_multi: bool,
    deferred_throttle: Option<SourceId>,
}

/// Decision taken after queuing a multishot arrival.
enum ThrottleAction {
    None,
    CancelNow,
    DeferCheck,
}

/// Queues the arrival a multishot completion carries, if any, on its
/// source, and enforces the source's ceiling: a connection nobody reads must
/// not drain the buffers for every other one. The cancellation goes through
/// the ring's own queue and completes the request the ordinary way; the owner
/// re-arms when it has drained what is queued.
///
/// For armed, non-throttled sources:
/// - whenever a waiting reader is being woken, stamps
///   `state.woken_epoch = throttle_epoch`;
/// - if `queued() > ceiling` and `state.woken_epoch == throttle_epoch`,
///   defers throttling by setting `state.pending_throttle_check` and
///   returning `true` (at most once per epoch) so woken tasks get a turn to
///   drain before `recheck_deferred_throttles` checks the ceiling;
/// - if `queued() > ceiling` and no reader was woken in this epoch, cancels
///   immediately.
fn queue_multishot_arrival(
    inner: &mut InnerSource,
    value: &cqueue::Entry,
    throttle_epoch: u64,
) -> bool {
    let has_waiters = !inner.wakers.waiters.is_empty();
    let action = {
        let SourceType::RecvMulti(state) = &mut inner.source_type else {
            return false;
        };
        if value.result() < 0 {
            return false;
        }
        if let Some(bid) = cqueue::buffer_select(value.flags()) {
            let len = value.result() as usize;
            let bids = state.buffers.borrow_mut().lent(bid, len);
            state.ready.push_back(crate::sys::Arrival {
                bids,
                len,
                taken: 0,
                returned_bids: 0,
                contig_run_end: 0,
            });
            state.queued_bytes += len;
        }
        if has_waiters && state.armed && !state.throttled {
            state.woken_epoch = throttle_epoch;
        }
        if state.armed && !state.throttled && state.queued() > state.ceiling {
            if state.woken_epoch == throttle_epoch {
                if !state.pending_throttle_check {
                    state.pending_throttle_check = true;
                    ThrottleAction::DeferCheck
                } else {
                    ThrottleAction::None
                }
            } else {
                state.throttled = true;
                ThrottleAction::CancelNow
            }
        } else {
            ThrottleAction::None
        }
    };
    match action {
        ThrottleAction::CancelNow => {
            if let Some(EnqueuedSource { id, queue, status }) = inner.enqueued.as_ref() {
                if *status == EnqueuedStatus::Dispatched {
                    queue.borrow_mut().cancel_request(*id);
                }
            }
            false
        }
        ThrottleAction::DeferCheck => true,
        ThrottleAction::None => false,
    }
}

/// Records a readiness completion on a [`SourceType::PollMulti`] source.
#[inline]
fn record_poll_multi_event(state: &mut super::PollMultiState) {
    state.ready_gen = state.ready_gen.wrapping_add(1);
}

/// Processes a single completion event, if any.
///
/// Entries with `user_data == 0` are internal untracked operations (such as
/// `POLL_REMOVE`, `CANCEL`, or RAII `CLOSE`) and retire without waking.
/// Entries tagged with [`LINK_TIMEOUT_USER_DATA_BIT`] release their
/// `SourceMap`-owned `PinnedTimespec` and retire without waking.
fn process_one_event<F, R>(
    cqe: Option<cqueue::Entry>,
    try_process: F,
    post_process: R,
    source_map: Rc<RefCell<SourceMap>>,
    throttle_epoch: u64,
) -> Option<Processed>
where
    F: FnOnce(Ref<'_, InnerSource>) -> Option<()>,
    R: FnOnce(RefMut<'_, InnerSource>, io::Result<usize>) -> io::Result<usize>,
{
    if let Some(value) = cqe {
        if value.user_data() == 0 {
            return Some(Processed {
                waiters: super::TakenWaiters::None,
                retired: true,
                was_poll_multi: false,
                deferred_throttle: None,
            });
        }
        if is_link_timeout_user_data(value.user_data()) {
            source_map
                .borrow_mut()
                .remove_link_timeout(value.user_data());
            return Some(Processed {
                waiters: super::TakenWaiters::None,
                retired: true,
                was_poll_multi: false,
                deferred_throttle: None,
            });
        }
        let id = from_user_data(value.user_data());

        if cqueue::more(value.flags()) {
            let (deferred, waiters) = source_map.borrow_mut().peek_source_mut(id, |mut inner| {
                let deferred = match &mut inner.source_type {
                    SourceType::PollMulti(state) => {
                        record_poll_multi_event(state);
                        false
                    }
                    _ => queue_multishot_arrival(&mut inner, &value, throttle_epoch),
                };
                (deferred, inner.wakers.take_waiters())
            });
            return Some(Processed {
                waiters,
                retired: false,
                was_poll_multi: false,
                deferred_throttle: deferred.then_some(id),
            });
        }

        let orphaned = matches!(
            source_map.borrow()[id].borrow().enqueued,
            Some(EnqueuedSource {
                status: EnqueuedStatus::Canceled,
                ..
            })
        );
        let src = source_map.borrow_mut().consume_source(id);

        let result = value.result();
        let was_poll_multi = matches!(src.borrow().source_type, SourceType::PollMulti(_));
        if orphaned && result >= 0 && src.borrow().source_type.creates_fd() {
            super::source::close_orphaned_fd(result as usize);
        }

        let mut waiters = super::TakenWaiters::None;
        if try_process(src.borrow()).is_none() {
            let timed = {
                let mut inner = src.borrow_mut();
                match &mut inner.source_type {
                    SourceType::RecvMulti(state) => {
                        state.armed = false;
                        queue_multishot_arrival(&mut inner, &value, throttle_epoch);
                    }
                    SourceType::PollMulti(state) => {
                        state.armed = false;
                        record_poll_multi_event(state);
                    }
                    _ => {}
                }
                inner.timeout.is_some()
            };
            let result = if timed {
                transmute_error(result)
            } else {
                completion_result(result)
            };
            let res = Some(post_process(src.borrow_mut(), result));
            waiters = {
                let mut inner_source = src.borrow_mut();
                inner_source.wakers.result = res;
                inner_source.wakers.take_waiters()
            };
        }
        return Some(Processed {
            waiters,
            retired: true,
            was_poll_multi,
            deferred_throttle: None,
        });
    }
    None
}

/// High bit of `io_uring` `user_data` reserved for `IORING_OP_LINK_TIMEOUT`
/// SQEs whose `PinnedTimespec` is retained in `SourceMap::link_timeouts`
/// until the timeout's own CQE retires (or `extract_one_chain` drains a
/// cancelled chain).
const LINK_TIMEOUT_USER_DATA_BIT: u64 = 1 << 63;

/// Tracks in-flight `io_uring` sources and independently owns the
/// `PinnedTimespec` (`Rc<KernelTimespec>`) handles for queued/in-flight
/// `IORING_OP_LINK_TIMEOUT` SQEs so partial kernel submits or early `Source`
/// drops/reconfigurations cannot free a timespec before the timeout SQE
/// retires.
#[derive(Debug, Default)]
struct SourceMap {
    sources: FreeList<Pin<Rc<RefCell<InnerSource>>>>,
    link_timeouts: Vec<Option<PinnedTimespec>>,
    free_link_timeouts: Vec<usize>,
}

pub(crate) type SourceId = Idx<Pin<Rc<RefCell<InnerSource>>>>;

fn from_user_data(user_data: u64) -> SourceId {
    debug_assert!(
        user_data != 0 && !is_link_timeout_user_data(user_data),
        "expected source user_data, got {user_data:#x}"
    );
    SourceId::from_raw((user_data - 1) as usize)
}

fn to_user_data(id: SourceId) -> u64 {
    let ud = (id.to_raw() as u64)
        .checked_add(1)
        .expect("source id overflowed u64");
    assert_eq!(
        ud & LINK_TIMEOUT_USER_DATA_BIT,
        0,
        "source id collided with link-timeout user_data bit"
    );
    ud
}

fn to_link_timeout_user_data(slot: usize) -> u64 {
    let slot = u64::try_from(slot).expect("link-timeout slot overflowed u64");
    assert_eq!(
        slot & LINK_TIMEOUT_USER_DATA_BIT,
        0,
        "link-timeout slot collided with tag bit"
    );
    slot | LINK_TIMEOUT_USER_DATA_BIT
}

fn is_link_timeout_user_data(user_data: u64) -> bool {
    (user_data & LINK_TIMEOUT_USER_DATA_BIT) != 0
}

fn from_link_timeout_user_data(user_data: u64) -> usize {
    debug_assert!(
        is_link_timeout_user_data(user_data),
        "expected link-timeout user_data, got {user_data:#x}"
    );
    (user_data & !LINK_TIMEOUT_USER_DATA_BIT) as usize
}

impl SourceMap {
    fn add_source(&mut self, source: &Source, queue: ReactorQueue) -> SourceId {
        let item = source.inner.clone();
        let id = self.sources.alloc(item);
        let status = EnqueuedStatus::Enqueued;
        source
            .inner
            .borrow_mut()
            .enqueued
            .replace(EnqueuedSource { id, queue, status });
        id
    }

    fn get(&self, id: SourceId) -> Option<&Pin<Rc<RefCell<InnerSource>>>> {
        self.sources.get(id)
    }

    fn peek_source_mut<R, Fn: for<'a> FnOnce(RefMut<'a, InnerSource>) -> R>(
        &mut self,
        id: SourceId,
        f: Fn,
    ) -> R {
        f(self.sources[id].borrow_mut())
    }

    fn consume_source(&mut self, id: SourceId) -> Pin<Rc<RefCell<InnerSource>>> {
        let source = self.sources.dealloc(id);
        source.borrow_mut().enqueued.take();
        source
    }

    /// Registers `ts` for a queued `IORING_OP_LINK_TIMEOUT` SQE and returns
    /// its tagged `user_data` value.
    fn add_link_timeout(&mut self, ts: PinnedTimespec) -> u64 {
        let slot = if let Some(slot) = self.free_link_timeouts.pop() {
            debug_assert!(self.link_timeouts[slot].is_none());
            self.link_timeouts[slot] = Some(ts);
            slot
        } else {
            let slot = self.link_timeouts.len();
            self.link_timeouts.push(Some(ts));
            slot
        };
        to_link_timeout_user_data(slot)
    }

    /// Releases the `PinnedTimespec` retained for a `LinkTimeout` SQE
    /// identified by its tagged `user_data` and recycles the slot.
    fn remove_link_timeout(&mut self, user_data: u64) {
        let slot = from_link_timeout_user_data(user_data);
        let removed = self.link_timeouts[slot]
            .take()
            .expect("link-timeout slot already empty");
        self.free_link_timeouts.push(slot);
        drop(removed);
    }

    #[cfg(test)]
    fn occupied(&self) -> usize {
        self.sources.occupied()
    }

    #[cfg(test)]
    fn link_timeout_occupied(&self) -> usize {
        self.link_timeouts
            .iter()
            .filter(|slot| slot.is_some())
            .count()
    }
}

impl std::ops::Index<SourceId> for SourceMap {
    type Output = Pin<Rc<RefCell<InnerSource>>>;

    fn index(&self, id: SourceId) -> &Self::Output {
        &self.sources[id]
    }
}

#[derive(Debug)]
pub(crate) struct UringQueueState {
    submissions: VecDeque<UringDescriptor>,
    cancellations: VecDeque<UringDescriptor>,
}

pub(crate) type ReactorQueue = Rc<RefCell<UringQueueState>>;

impl UringQueueState {
    fn with_capacity(cap: usize) -> ReactorQueue {
        Rc::new(RefCell::new(UringQueueState {
            submissions: VecDeque::with_capacity(cap),
            cancellations: VecDeque::new(),
        }))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.submissions.is_empty() && self.cancellations.is_empty()
    }

    pub(crate) fn has_cancellations(&self) -> bool {
        !self.cancellations.is_empty()
    }

    pub(crate) fn cancel_request(&mut self, id: SourceId) {
        self.cancellations.push_back(UringDescriptor {
            args: UringOpDescriptor::Cancel(to_user_data(id)),
            fd: -1,
            flags: squeue::Flags::empty(),
            user_data: 0,
        });
    }
}

pub(crate) trait UringCommon {
    fn submission_queue(&mut self) -> ReactorQueue;
    fn submit_sqes(&mut self) -> io::Result<usize>;
    /// `&mut self` because the ring's queue accessors need exclusive access.
    fn waiting_kernel_submission(&mut self) -> usize;
    #[allow(unused)]
    fn in_kernel(&self) -> usize;
    fn waiting_kernel_collection(&mut self) -> usize;
    fn needs_kernel_enter(&mut self) -> bool;
    fn can_sleep(&mut self) -> bool;
    /// None if it wasn't possible to acquire an `sqe`. `Some(true)` if it was
    /// possible and there was something to dispatch. `Some(false)` if there
    /// was nothing to dispatch
    fn submit_one_event(&mut self, queue: &mut VecDeque<UringDescriptor>) -> Option<bool>;
    /// Return `None` if no event is completed, `Some(true)` for a task is woken
    /// up and `Some(false)` for not.
    fn consume_one_event(&mut self) -> Option<bool>;
    fn name(&self) -> &'static str;
    fn io_stats_mut(&mut self) -> &mut RingIoStats;
    fn io_stats_for_task_queue_mut(&mut self, handle: TaskQueueHandle) -> &mut RingIoStats;
    fn submitter(&mut self) -> io_uring::Submitter<'_>;
    fn may_rush(&self) -> bool {
        true
    }

    fn consume_sqe_queue(
        &mut self,
        queue: &mut VecDeque<UringDescriptor>,
        mut dispatch: bool,
    ) -> io::Result<usize> {
        loop {
            match self.submit_one_event(queue) {
                None => {
                    dispatch = true;
                    break;
                }
                Some(true) => {}
                Some(false) => break,
            }
        }

        if dispatch && self.needs_kernel_enter() {
            self.submit_sqes()
        } else {
            Ok(0)
        }
    }

    /// We will not dispatch the cancellation queue unless we need to.
    /// Dispatches will come from the submission queue.
    fn consume_cancellation_queue(&mut self) -> io::Result<usize> {
        let q = self.submission_queue();
        let mut queue = q.borrow_mut();
        self.consume_sqe_queue(&mut queue.cancellations, false)
    }

    fn consume_submission_queue(&mut self) -> io::Result<usize> {
        let q = self.submission_queue();
        let mut queue = q.borrow_mut();
        self.consume_sqe_queue(&mut queue.submissions, true)
    }

    fn consume_completion_queue(&mut self, woke: &mut usize) -> usize {
        let mut completed = 0;
        loop {
            match self.consume_one_event() {
                None => break,
                Some(false) => completed += 1,
                Some(true) => {
                    completed += 1;
                    *woke += 1;
                }
            }
        }
        completed
    }

    /// It is important to process cancellations as soon as we see them,
    /// which is why they go into a separate queue. The reason is that
    /// cancellations can be racy if they are left to their own devices.
    ///
    /// Imagine that you have a write request to fd 3 and wants to cancel it.
    /// But before the cancellation is run fd 3 gets closed and another file
    /// is opened with the same fd.
    fn flush_cancellations(&mut self, woke: &mut usize) {
        let mut cnt = 0;
        loop {
            if self.consume_cancellation_queue().is_ok()
                && self.submission_queue().borrow().cancellations.is_empty()
            {
                break;
            }
            self.consume_completion_queue(woke);
            cnt += 1;
            if cnt > 1_000_000 {
                panic!(
                    "i tried literally a million times but couldn't flush to the {} ring",
                    self.name()
                );
            }
        }
        self.consume_completion_queue(woke);
    }

    fn poll(&mut self, woke: &mut usize) -> io::Result<()> {
        self.consume_cancellation_queue()
            .or_else(Reactor::busy_ok)
            .or_else(Reactor::again_ok)
            .or_else(Reactor::intr_ok)?;
        self.consume_submission_queue()
            .or_else(Reactor::busy_ok)
            .or_else(Reactor::again_ok)
            .or_else(Reactor::intr_ok)?;
        self.consume_completion_queue(woke);
        Ok(())
    }
}

/// Tries each `io_uring` setup configuration in order, falling back to the
/// next attempt strictly on `EINVAL` (unsupported setup flag on an older
/// kernel). Resource-exhaustion and permission errors (`ENOMEM`, `EMFILE`,
/// `EPERM`, etc.) are propagated immediately instead of being masked.
fn build_ring_with_fallbacks<T>(size: u32, attempts: &[fn(u32) -> io::Result<T>]) -> io::Result<T> {
    let last = attempts.len().checked_sub(1).expect("at least one attempt");
    for (idx, attempt) in attempts.iter().enumerate() {
        match attempt(size) {
            Ok(ring) => return Ok(ring),
            Err(err) if idx < last && err.raw_os_error() == Some(libc::EINVAL) => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

struct PollRing {
    ring: IoUring,
    size: usize,
    submission_queue: ReactorQueue,
    allocator: Rc<UringBufferAllocator>,
    stats: RingIoStats,
    task_queue_stats: AHashMap<TaskQueueHandle, RingIoStats>,
    source_map: Rc<RefCell<SourceMap>>,
    in_kernel: usize,
}

impl PollRing {
    fn new(
        size: usize,
        allocator: Rc<UringBufferAllocator>,
        source_map: Rc<RefCell<SourceMap>>,
    ) -> io::Result<Self> {
        let ring = build_ring_with_fallbacks(
            size as u32,
            &[
                |entries| {
                    IoUring::builder()
                        .setup_iopoll()
                        .setup_single_issuer()
                        .build(entries)
                },
                |entries| IoUring::builder().setup_iopoll().build(entries),
            ],
        )?;
        Ok(PollRing {
            size,
            ring,
            submission_queue: UringQueueState::with_capacity(size * 4),
            allocator,
            stats: RingIoStats::default(),
            task_queue_stats: AHashMap::new(),
            source_map,
            in_kernel: 0,
        })
    }

    pub(crate) fn alloc_dma_buffer(&mut self, size: usize) -> DmaBuffer {
        self.allocator.new_buffer(size).unwrap()
    }
}

impl UringCommon for PollRing {
    fn name(&self) -> &'static str {
        "poll"
    }

    fn io_stats_mut(&mut self) -> &mut RingIoStats {
        &mut self.stats
    }

    fn io_stats_for_task_queue_mut(&mut self, handle: TaskQueueHandle) -> &mut RingIoStats {
        self.task_queue_stats.entry(handle).or_default()
    }

    fn submitter(&mut self) -> io_uring::Submitter<'_> {
        self.ring.submitter()
    }

    /// We need to enter the kernel to submit and collect CQEs so if the number
    /// of submitted requests doesn't match the number of request we collected,
    /// we need to poll.
    fn needs_kernel_enter(&mut self) -> bool {
        self.in_kernel > 0 || self.waiting_kernel_submission() > 0
    }

    fn can_sleep(&mut self) -> bool {
        self.submission_queue.borrow().is_empty() && !self.needs_kernel_enter()
    }

    fn waiting_kernel_submission(&mut self) -> usize {
        self.ring.submission().len()
    }

    fn in_kernel(&self) -> usize {
        self.in_kernel
    }

    fn waiting_kernel_collection(&mut self) -> usize {
        self.ring.completion().len()
    }

    fn submission_queue(&mut self) -> ReactorQueue {
        self.submission_queue.clone()
    }

    fn submit_sqes(&mut self) -> io::Result<usize> {
        let x = self.ring.submit()?;
        self.in_kernel += x;
        Ok(x)
    }

    /// Reaps the completion before the closure below borrows `self`, since
    /// the completion queue borrows the ring exclusively.
    fn consume_one_event(&mut self) -> Option<bool> {
        let source_map = self.source_map.clone();
        let cqe = self.ring.completion().next();
        process_one_event(
            cqe,
            |_| None,
            |mut src, res| {
                record_stats(self, &mut src, &res);
                res
            },
            source_map,
            0,
        )
        .map(|processed| {
            if processed.retired {
                self.in_kernel -= 1;
            }
            super::wake_all(processed.waiters)
        })
    }

    fn submit_one_event(&mut self, queue: &mut VecDeque<UringDescriptor>) -> Option<bool> {
        submit_event_chain(
            &mut self.source_map.borrow_mut(),
            &mut self.ring,
            self.allocator.clone(),
            queue,
            self.size,
            None,
        )
    }
}

/// The buffer group a ring's provided buffers are registered under. One
/// group per ring is all multishot receive needs.
const RECV_BUFFER_GROUP: u16 = 0;

/// The most Linux moves in one read, `MAX_RW_COUNT` with 4 KiB pages. A read
/// asks for no more than this, so its buffer, the range a scheduler can serve
/// from it and the length the ring is given all agree, and none exceeds the
/// `u32` an entry carries. Short reads are the answer to asking for more
/// anyway, and the value is aligned for direct I/O.
pub(crate) const MAX_RW_COUNT: usize = 0x7fff_f000;

/// The length an entry carries for `len` bytes of buffer. An entry holds a
/// `u32`, and casting a longer length wraps: four GiB became zero, which a
/// write reports as nothing written and a receive as the end of the stream.
/// Linux moves no more than [`MAX_RW_COUNT`] at once anyway, so asking for
/// that much gives the caller the short count `write(2)` would.
fn entry_len(len: usize) -> u32 {
    len.min(MAX_RW_COUNT) as u32
}

/// `IORING_ENTER_GETEVENTS`, the same value on every architecture: an entry
/// that asks for events, which is what runs a deferred ring's task work.
const GETEVENTS: u32 = 1;

/// Receive buffers lent to the kernel through a provided-buffer ring.
///
/// `entries` is the ring the kernel reads buffer descriptors from and
/// `memory` the buffers themselves, `count` of `size` bytes each, both
/// page-aligned and alive for as long as the registration. Handing a buffer
/// back is a write to the ring's tail, no syscall.
///
/// The kernel wants the ring's entry count to be a power of two; the number
/// of buffers in it is anyone's, so `ring_entries` is the power of two at or
/// above `count` and the buffers are exactly `count`. Rounding the buffers
/// up instead cost up to twice the memory asked for.
pub(crate) struct ProvidedBuffers {
    entries: *mut types::BufRingEntry,
    memory: *mut u8,
    ring_entries: u16,
    count: u16,
    size: usize,
    tail: u16,
    /// One bit per buffer, set while the kernel has filled it and nobody has
    /// given it back. This is the invariant the unsafe below rests on: a
    /// buffer is read only while lent, and given back exactly once. A
    /// counter hid a double return; the set catches it.
    lent: Vec<u64>,
    /// The buffers in the order the kernel will take them, which is the
    /// order they were given back in. A bundled completion names only its
    /// first buffer; the rest are the entries after it here. Completions
    /// usually arrive in this order, but one the kernel batches, such as a
    /// request's last, can be posted after a later selection's, so a
    /// completion's buffers are found where they are rather than at the
    /// front.
    order: std::collections::VecDeque<u16>,
}

impl ProvidedBuffers {
    /// Registers `count` buffers of `size` bytes with `ring`. `count` is
    /// between 1 and 32768 and `size` between 1 and the kernel's 32-bit
    /// length, which [`RecvBuffers`](crate::RecvBuffers) guarantees and this
    /// checks again, once per executor, because the allocations below are
    /// unsafe on a zero or wrapped size. The memory must outlive the
    /// registration and every request armed on it: the kernel cancels armed
    /// requests when the ring is released, and the reactor keeps this behind
    /// an `Rc` that every multishot source holds.
    fn register(ring: &IoUring, count: usize, size: usize) -> io::Result<Self> {
        assert!(
            (1..=32768).contains(&count) && (1..=u32::MAX as usize).contains(&size),
            "provided buffers: {count} buffers of {size} bytes is outside what the kernel takes"
        );
        let ring_entries = count.next_power_of_two() as u16;
        let bytes = count
            .checked_mul(size)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let count = count as u16;
        let ring_layout = Layout::from_size_align(
            ring_entries as usize * size_of::<types::BufRingEntry>(),
            4096,
        )
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let memory_layout = Layout::from_size_align(bytes, 4096)
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let entries =
            unsafe { alloc::alloc::alloc_zeroed(ring_layout) } as *mut types::BufRingEntry;
        if entries.is_null() {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        let memory = unsafe { alloc::alloc::alloc_zeroed(memory_layout) };
        if memory.is_null() {
            unsafe { alloc::alloc::dealloc(entries as *mut u8, ring_layout) };
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        if let Err(err) = unsafe {
            ring.submitter().register_buf_ring_with_flags(
                entries as u64,
                ring_entries,
                RECV_BUFFER_GROUP,
                0,
            )
        } {
            unsafe {
                alloc::alloc::dealloc(entries as *mut u8, ring_layout);
                alloc::alloc::dealloc(memory, memory_layout);
            }
            return Err(err);
        }
        let mut buffers = ProvidedBuffers {
            entries,
            memory,
            ring_entries,
            count,
            size,
            tail: 0,
            lent: vec![0; (count as usize).div_ceil(64)],
            order: std::collections::VecDeque::with_capacity(count as usize),
        };
        for bid in 0..count {
            buffers.lent[bid as usize / 64] |= 1 << (bid % 64);
            buffers.give_back(bid);
        }
        buffers.publish();
        Ok(buffers)
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.count as usize
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// How many buffers are filled and waiting to be given back.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.lent.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Where buffer `bid` starts, for a test that checks the layout without
    /// borrowing a buffer the kernel holds.
    #[cfg(test)]
    pub(crate) fn address(&self, bid: u16) -> usize {
        self.memory as usize + bid as usize * self.size
    }

    fn is_lent(&self, bid: u16) -> bool {
        self.lent[bid as usize / 64] & (1 << (bid % 64)) != 0
    }

    /// Whether `bid` is within this pool and currently lent to a stream.
    pub(crate) fn is_lent_valid(&self, bid: u16) -> bool {
        bid < self.count && self.is_lent(bid)
    }

    /// Records that the kernel filled `len` bytes starting at buffer
    /// `first`, over as many consecutive ring entries as that takes, and
    /// returns them in order. They are the receiver's to give back.
    fn lent(&mut self, first: u16, len: usize) -> smallvec::SmallVec<[u16; 8]> {
        let needed = if len == 0 { 1 } else { len.div_ceil(self.size) };
        let at = self
            .order
            .iter()
            .position(|&bid| bid == first)
            .expect("the kernel filled a buffer it was never given");
        assert!(
            at + needed <= self.order.len(),
            "a completion spans more buffers than the ring holds after its first"
        );
        let bids: smallvec::SmallVec<[u16; 8]> = self.order.drain(at..at + needed).collect();
        for &bid in &bids {
            assert!(
                !self.is_lent(bid),
                "the kernel filled buffer {bid} while it was still lent out"
            );
            self.lent[bid as usize / 64] |= 1 << (bid % 64);
        }
        bids
    }

    /// The bytes the kernel wrote into buffer `bid`, `len` of them. Sound
    /// because `bid` is lent: the kernel writes a buffer only while it sits
    /// in the ring, a lent buffer is out of the ring until given back, and
    /// giving back needs `&mut self`, which this borrow excludes. `len` is at
    /// most the buffer's size, so the slice stays inside the allocation.
    pub(crate) fn bytes(&self, bid: u16, len: usize) -> &[u8] {
        assert!(bid < self.count && self.is_lent(bid) && len <= self.size);
        unsafe { std::slice::from_raw_parts(self.memory.add(bid as usize * self.size), len) }
    }

    /// Raw pointer to `len` contiguous bytes starting at `offset` within
    /// `first_bid`, spanning the physically adjacent lent buffers `bids`
    /// inside `self.memory`.
    ///
    /// Returns a raw pointer derived directly from `self.memory` rather than a
    /// borrow of `self`, so an exclusive owner of the multishot source can
    /// release its `RefCell` guard before exposing `&[u8]` to callers while
    /// keeping every buffer in `bids` lent for the slice's lifetime.
    ///
    /// Performs O(1) release-mode endpoint, lentness, and slice-length checks
    /// on every call (while the caller validates every buffer in each newly
    /// discovered contiguous run once on cache miss), and re-checks every
    /// interior buffer and adjacency step in debug and Miri builds.
    pub(crate) fn contiguous_ptr(
        &self,
        first_bid: u16,
        offset: usize,
        len: usize,
        bids: &[u16],
    ) -> *const u8 {
        let run_len = bids.len();
        assert!(run_len > 0 && bids[0] == first_bid);
        let last_bid = bids[run_len - 1];
        assert!(usize::from(last_bid).checked_sub(usize::from(first_bid)) == Some(run_len - 1));
        assert!(first_bid < self.count && self.is_lent(first_bid));
        assert!(last_bid < self.count && self.is_lent(last_bid));
        assert!(offset < self.size);
        assert!(offset
            .checked_add(len)
            .is_some_and(|e| e <= run_len * self.size));
        let start_byte = first_bid as usize * self.size + offset;
        let end_byte = start_byte
            .checked_add(len)
            .expect("contiguous_ptr byte range overflow");
        assert!(end_byte <= self.count as usize * self.size);
        debug_assert!(bids
            .iter()
            .all(|&bid| bid < self.count && self.is_lent(bid)));
        debug_assert!(bids.windows(2).all(|w| w[0].checked_add(1) == Some(w[1])));
        unsafe { self.memory.add(start_byte) }
    }

    /// Whether the entire byte range of `slice` lies within this pool's
    /// registered `memory` allocation rather than a stream's `RxBuf`.
    #[cfg(test)]
    pub(crate) fn contains_slice(&self, slice: &[u8]) -> bool {
        let base = self.memory as usize;
        let end = base + self.count as usize * self.size;
        let ptr = slice.as_ptr() as usize;
        let slice_end = ptr.saturating_add(slice.len());
        ptr >= base && slice_end <= end
    }

    /// Queues buffer `bid`, which must be lent, for the kernel to pick
    /// again. Visible to the kernel after [`publish`](Self::publish). Sound
    /// because the ring has `ring_entries` slots and never more than `count`
    /// buffers in it, so the masked tail never reaches a slot the kernel has
    /// not consumed; a buffer given back twice would break that, which is
    /// why the lent set is checked rather than counted.
    pub(crate) fn give_back(&mut self, bid: u16) {
        assert!(
            self.is_lent(bid),
            "buffer {bid} given back while the kernel held it, or twice"
        );
        self.lent[bid as usize / 64] &= !(1 << (bid % 64));
        self.order.push_back(bid);
        let slot = (self.tail & (self.ring_entries - 1)) as usize;
        unsafe {
            let entry = &mut *self.entries.add(slot);
            entry.set_addr(self.memory.add(bid as usize * self.size) as u64);
            entry.set_len(self.size as u32);
            entry.set_bid(bid);
        }
        self.tail = self.tail.wrapping_add(1);
    }

    /// Makes every buffer given back so far visible to the kernel. The
    /// tail lives in the first ring entry, where the kernel reads it with
    /// acquire ordering after this release store; `entries` is alive for as
    /// long as `self`.
    pub(crate) fn publish(&self) {
        unsafe {
            let tail =
                types::BufRingEntry::tail(self.entries) as *const std::sync::atomic::AtomicU16;
            (*tail).store(self.tail, std::sync::atomic::Ordering::Release);
        }
    }
}

#[cfg(test)]
impl ProvidedBuffers {
    /// Builds the allocations of [`register`](Self::register) without
    /// registering them with the kernel, for Miri probes of the provided
    /// buffer lifecycle.
    ///
    /// Mirrors [`register`](Self::register)'s bounds checks: `count` in
    /// `1..=32768` ensures `ring_entries = count.next_power_of_two()` is a
    /// non-zero power of two fitting in `u16`, `size` in `1..=u32::MAX`
    /// ensures non-zero buffer sizes fitting in ring entries, and checked
    /// multiplication prevents layout overflow. Both allocations are therefore
    /// non-zero and valid for `alloc_zeroed`, both returned pointers are
    /// checked for null before constructing `Self`, and `entries` is
    /// deallocated with `ring_layout` if `memory` fails so `Drop` always sees
    /// live allocations matching its deallocation layouts.
    pub(crate) fn unregistered(count: usize, size: usize) -> Self {
        assert!(
            (1..=32768).contains(&count) && (1..=u32::MAX as usize).contains(&size),
            "provided buffers: {count} buffers of {size} bytes is outside valid bounds"
        );
        let ring_entries = count.next_power_of_two() as u16;
        let ring_bytes = (ring_entries as usize)
            .checked_mul(size_of::<types::BufRingEntry>())
            .expect("provided buffers ring layout overflow");
        let memory_bytes = count
            .checked_mul(size)
            .expect("provided buffers memory layout overflow");
        let ring_layout = Layout::from_size_align(ring_bytes, 4096)
            .expect("invalid provided buffers ring layout");
        let memory_layout = Layout::from_size_align(memory_bytes, 4096)
            .expect("invalid provided buffers memory layout");
        let entries =
            unsafe { alloc::alloc::alloc_zeroed(ring_layout) } as *mut types::BufRingEntry;
        assert!(
            !entries.is_null(),
            "failed to allocate provided buffers ring entries"
        );
        let memory = unsafe { alloc::alloc::alloc_zeroed(memory_layout) };
        if memory.is_null() {
            unsafe { alloc::alloc::dealloc(entries as *mut u8, ring_layout) };
            panic!("failed to allocate provided buffers backing memory");
        }
        let count = count as u16;
        let mut buffers = ProvidedBuffers {
            entries,
            memory,
            ring_entries,
            count,
            size,
            tail: 0,
            lent: vec![0; (count as usize).div_ceil(64)],
            order: std::collections::VecDeque::with_capacity(count as usize),
        };
        for bid in 0..count {
            buffers.lent[bid as usize / 64] |= 1 << (bid % 64);
            buffers.give_back(bid);
        }
        buffers.publish();
        buffers
    }

    /// Simulates the kernel writing `len` bytes starting at the head of
    /// `order`, as a bundled multishot receive does, through the raw backing
    /// allocation pointer.
    pub(crate) fn kernel_fill(&mut self, len: usize, seed: u8) -> (u16, usize) {
        let first = *self.order.front().unwrap();
        let needed = if len == 0 { 1 } else { len.div_ceil(self.size) };
        let mut left = len;
        let mut v = seed;
        for i in 0..needed {
            let bid = self.order[i];
            assert!(!self.is_lent(bid), "probe: kernel writing a lent buffer");
            let n = left.min(self.size);
            for j in 0..n {
                unsafe { self.memory.add(bid as usize * self.size + j).write(v) };
                v = v.wrapping_add(1);
            }
            left -= n;
        }
        (first, len)
    }

    /// Simulates concurrent kernel receives for other sockets scribbling on
    /// every unlent buffer currently owned by the kernel.
    pub(crate) fn kernel_scribble_unlent(&mut self) {
        for bid in 0..self.count {
            if !self.is_lent(bid) {
                for j in 0..self.size {
                    unsafe { self.memory.add(bid as usize * self.size + j).write(0xEE) };
                }
            }
        }
    }

    /// Marks the buffers written by [`kernel_fill`](Self::kernel_fill) as
    /// lent, matching what the completion reaper does.
    pub(crate) fn lend_for_probe(
        &mut self,
        first: u16,
        len: usize,
    ) -> smallvec::SmallVec<[u16; 8]> {
        self.lent(first, len)
    }
}

impl fmt::Debug for ProvidedBuffers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvidedBuffers")
            .field("count", &self.count)
            .field("size", &self.size)
            .field(
                "held",
                &self.lent.iter().map(|w| w.count_ones()).sum::<u32>(),
            )
            .finish()
    }
}

impl Drop for ProvidedBuffers {
    /// Frees the two allocations of [`register`](Self::register) with the
    /// layouts they were made with. The ring this was registered with is
    /// declared before it in [`SleepableRing`] and every multishot source
    /// holds this behind an `Rc`, so by the time this runs the ring is
    /// closed, the kernel has cancelled what was armed on it, and no slice
    /// into the memory is live.
    fn drop(&mut self) {
        unsafe {
            alloc::alloc::dealloc(
                self.entries as *mut u8,
                Layout::from_size_align_unchecked(
                    self.ring_entries as usize * size_of::<types::BufRingEntry>(),
                    4096,
                ),
            );
            alloc::alloc::dealloc(
                self.memory,
                Layout::from_size_align_unchecked(self.count as usize * self.size, 4096),
            );
        }
    }
}

/// Role of a sleepable `io_uring` instance, determining which kernel setup
/// flags are sound for its wakeup and polling contract.
///
/// `IORING_SETUP_COOP_TASKRUN` and `IORING_SETUP_DEFER_TASKRUN` are mutually
/// exclusive with `IORING_SETUP_SQPOLL`, which Glommio never enables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepableRingKind {
    /// General I/O ring: `SINGLE_ISSUER` only, falling back on `EINVAL` to
    /// plain. Must never use `DEFER_TASKRUN` because `socket_ring` watches
    /// this ring's fd via `POLL_ADD` when sleeping, and must not enable
    /// `COOP_TASKRUN` because `throughput_preemption_timeout_src` relies on
    /// kernel task work posting the timeout completion and linked `eventfd`
    /// write while an executor task is still running in userspace.
    Main,
    /// Preemption, latency timer, and `eventfd` ring: `SINGLE_ISSUER` only,
    /// falling back on `EINVAL` to plain. Must never enable `DEFER_TASKRUN`
    /// or `COOP_TASKRUN` because `need_preempt()` polls its CQ in userspace
    /// without entering the kernel and sleeping rings watch its fd via
    /// `POLL_ADD`.
    Latency,
    /// Multishot receive ring: `SINGLE_ISSUER | DEFER_TASKRUN`
    /// (`cooperative = true`), falling back on `EINVAL` to
    /// `SINGLE_ISSUER | COOP_TASKRUN | TASKRUN_FLAG`, then
    /// `COOP_TASKRUN | TASKRUN_FLAG`, then plain.
    Socket,
    /// Lazy readiness-only socket ring (`PollMulti` without provided buffers):
    /// `SINGLE_ISSUER | DEFER_TASKRUN | TASKRUN_FLAG` so idle keep-alive sockets
    /// pay zero `io_uring_enter` syscalls per pass while active arrivals keep
    /// full `DEFER_TASKRUN` batching. Safe to inspect `IORING_SQ_TASKRUN`
    /// because provided-buffer `RecvMulti` never runs on a lazy ring.
    PollSocket,
}

struct BuiltSleepableRing {
    ring: IoUring,
    cooperative: bool,
    taskrun_flag: bool,
}

struct SleepableRing {
    ring: IoUring,
    /// Declared after `ring` so the registration is released first. Shared
    /// with every multishot source, which gives its buffers back through it.
    provided_buffers: Option<Rc<RefCell<ProvidedBuffers>>>,
    /// Whether the kernel was told to defer this ring's task work until
    /// this thread enters the ring (`IORING_SETUP_DEFER_TASKRUN`, which
    /// needs `IORING_SETUP_SINGLE_ISSUER`). A poll wakeup then only queues
    /// the receive; it runs, and takes everything the socket holds, when the
    /// reactor enters, so a burst of arrivals costs one receive and one
    /// completion instead of one of each per arrival. Nothing such a ring
    /// completes is posted until it is entered, so every entry on it asks
    /// for events, and the reactor enters it once per pass.
    ///
    /// The kernel also reports pending work in the submission queue's flags
    /// (`IORING_SQ_TASKRUN`), and that flag is deliberately never read when
    /// `cooperative` is true: a multishot receive that re-queues itself while
    /// the work runs leaves it set over an empty queue, where no entry clears
    /// it, and a reactor that took it for pending work spun at 140k entries a
    /// second.
    cooperative: bool,
    /// Whether this ring was configured with `IORING_SETUP_COOP_TASKRUN |
    /// IORING_SETUP_TASKRUN_FLAG` (never set alongside [`Self::cooperative`]).
    /// When set, `IORING_SQ_TASKRUN` and `IORING_SQ_CQ_OVERFLOW` are checked
    /// before consuming completions and deciding whether to sleep.
    taskrun_flag: bool,
    /// Whether a stream reaping inline has already paid the one entry it is
    /// allowed between two reactor passes. Reset by the pass and by a reap
    /// that found something, so a burst of empty polls costs one syscall.
    /// The pass reads it too: an entry a few microseconds old has run the
    /// deferred work already, and a pass that entered again behind it was
    /// a busy poll that found the reply before the sleep could park, at
    /// the cost of the whole core.
    inline_enter_spent: bool,
    size: usize,
    submission_queue: ReactorQueue,
    name: &'static str,
    allocator: Rc<UringBufferAllocator>,
    stats: RingIoStats,
    task_queue_stats: AHashMap<TaskQueueHandle, RingIoStats>,
    source_map: Rc<RefCell<SourceMap>>,
    in_kernel: usize,
    /// Number of SQEs from the front of the kernel SQ that must still be
    /// submitted before the currently installed `eventfd` read SQE is in the
    /// kernel (`0` when no `eventfd` read is waiting submission).
    eventfd_pending_sqes: usize,
    /// Persistent `IORING_POLL_ADD_MULTI` SQEs pushed to this ring (waiting
    /// submission or in kernel) and not yet retired. Excluded from throughput
    /// preemption depth accounting so idle open sockets do not arm the
    /// throughput timer on every pass.
    persistent_in_kernel: usize,
    /// Non-zero generation counter incremented whenever woken tasks have had a
    /// turn to run before a socket-ring pass. Lets `queue_multishot_arrival`
    /// tell whether a source woke a reader in the current turn without adding
    /// under-ceiling sources to [`Self::deferred_throttle_checks`].
    throttle_epoch: u64,
    /// Over-ceiling multishot sources whose waiting reader was woken in the
    /// current turn and whose ceiling must be rechecked once woken tasks have
    /// had a turn to drain.
    deferred_throttle_checks: Vec<SourceId>,
    /// Waiters harvested when reaping CQEs without invoking wakers (during
    /// `into_raw_fd()` / `LocalExecutor::run` exit cancellation flushes) to
    /// prevent CQ overflow without reentrant waker execution. Drained on the
    /// next normal completion reap and prevents the reactor from sleeping
    /// while non-empty.
    deferred_wakes: Vec<super::TakenWaiters>,
    /// Counts `io_uring_enter` calls made on this ring in test builds so
    /// probes can assert zero-syscall fast paths deterministically.
    #[cfg(test)]
    enter_count: u64,
}

impl Drop for SleepableRing {
    /// Takes the buffer ring back from the kernel while the ring is still
    /// open, as liburing's own teardown does, so nothing the kernel finishes
    /// after the ring closes can select a buffer from memory about to be
    /// freed.
    fn drop(&mut self) {
        if self.provided_buffers.is_some() {
            let _ = self.ring.submitter().unregister_buf_ring(RECV_BUFFER_GROUP);
        }
    }
}

/// Minimum completion-queue entries requested for socket rings
/// (`PollSocket` and `Socket`). Linux sizes an `io_uring`'s internal
/// `cancel_table` hash buckets from `cq_entries`; the default `2 * 128 = 256`
/// buckets turn `close(fd)` into an `O(K)` hash-chain scan when thousands of
/// persistent `PollMulti` or `RecvMulti` requests stay armed on the ring.
/// Requesting at least 8,192 CQ entries (~128 KiB) gives 32x more hash buckets
/// and headroom for burst wakeups without CQ overflow, falling back cleanly to
/// default CQ sizing on `EINVAL` (pre-5.5 kernels) or `ENOMEM` (tight
/// `RLIMIT_MEMLOCK` / cgroup limits).
const SOCKET_RING_MIN_CQ_ENTRIES: u32 = 8192;

/// Builds a socket `IoUring` with at least [`SOCKET_RING_MIN_CQ_ENTRIES`] CQ
/// entries when the kernel accepts `IORING_SETUP_CQSIZE`, falling back to the
/// kernel default CQ size on `EINVAL` or `ENOMEM` while keeping the same setup
/// flags.
fn build_socket_ring_with_cqsize(
    entries: u32,
    configure: impl Fn(&mut io_uring::Builder) -> &mut io_uring::Builder,
) -> io::Result<IoUring> {
    let default_cq = entries.saturating_mul(2);
    let cq_entries = default_cq.max(SOCKET_RING_MIN_CQ_ENTRIES);
    if cq_entries > default_cq {
        let mut builder = IoUring::builder();
        configure(&mut builder).setup_cqsize(cq_entries);
        match builder.build(entries) {
            Ok(ring) => return Ok(ring),
            Err(err) if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOMEM)) => {}
            Err(err) => return Err(err),
        }
    }
    let mut builder = IoUring::builder();
    configure(&mut builder);
    builder.build(entries)
}

impl SleepableRing {
    /// Maximum `io_uring_enter(GETEVENTS)` iterations per pass when draining
    /// deferred/cooperative task work so a single burst wakes hundreds or
    /// thousands of ready sockets without spinning unboundedly under
    /// continuous traffic.
    const MAX_TASKRUN_DRAIN_ITERS: usize = 256;

    /// Maximum queued `AsyncCancel` SQEs coalesced into the SQ alongside
    /// pending submissions on a `DEFER_TASKRUN` ring so routine close+accept
    /// churn pays one `io_uring_enter` instead of two. Capped at 8 (at most 16
    /// cancel CQEs) so a coalesced batch stays safely below Linux's 20/40
    /// `io_run_local_work` completion cap.
    const DEFER_CANCEL_COALESCE_MAX: usize = 8;

    /// Builds the ring using the `EINVAL`-only kernel-probed setup flag
    /// cascade for `kind`.
    fn new(
        size: usize,
        name: &'static str,
        allocator: Rc<UringBufferAllocator>,
        source_map: Rc<RefCell<SourceMap>>,
        kind: SleepableRingKind,
    ) -> io::Result<Self> {
        check_uring_support()?;
        #[cfg(test)]
        if let Some(err) = sys::test_support::take_ring_setup_failure() {
            return Err(err);
        }
        let attempts: &[fn(u32) -> io::Result<BuiltSleepableRing>] = match kind {
            SleepableRingKind::Latency | SleepableRingKind::Main => &[
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: IoUring::builder().setup_single_issuer().build(entries)?,
                        cooperative: false,
                        taskrun_flag: false,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: IoUring::new(entries)?,
                        cooperative: false,
                        taskrun_flag: false,
                    })
                },
            ],
            SleepableRingKind::PollSocket => &[
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_single_issuer()
                                .setup_defer_taskrun()
                                .setup_taskrun_flag()
                        })?,
                        cooperative: true,
                        taskrun_flag: true,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_single_issuer()
                                .setup_coop_taskrun()
                                .setup_taskrun_flag()
                        })?,
                        cooperative: false,
                        taskrun_flag: true,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_coop_taskrun().setup_taskrun_flag()
                        })?,
                        cooperative: false,
                        taskrun_flag: true,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| b.setup_single_issuer())?,
                        cooperative: false,
                        taskrun_flag: false,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| b)?,
                        cooperative: false,
                        taskrun_flag: false,
                    })
                },
            ],
            SleepableRingKind::Socket => &[
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_single_issuer().setup_defer_taskrun()
                        })?,
                        cooperative: true,
                        taskrun_flag: false,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_single_issuer()
                                .setup_coop_taskrun()
                                .setup_taskrun_flag()
                        })?,
                        cooperative: false,
                        taskrun_flag: true,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| {
                            b.setup_coop_taskrun().setup_taskrun_flag()
                        })?,
                        cooperative: false,
                        taskrun_flag: true,
                    })
                },
                |entries| {
                    Ok(BuiltSleepableRing {
                        ring: build_socket_ring_with_cqsize(entries, |b| b)?,
                        cooperative: false,
                        taskrun_flag: false,
                    })
                },
            ],
        };
        let built = build_ring_with_fallbacks(size as u32, attempts)?;
        debug_assert!(
            !built.ring.params().is_setup_sqpoll(),
            "COOP_TASKRUN and DEFER_TASKRUN are mutually exclusive with IORING_SETUP_SQPOLL"
        );
        debug_assert!(
            !(kind == SleepableRingKind::Socket && built.cooperative && built.taskrun_flag),
            "RecvMulti DEFER_TASKRUN rings must never inspect IORING_SQ_TASKRUN"
        );
        Ok(SleepableRing {
            ring: built.ring,
            provided_buffers: None,
            cooperative: built.cooperative,
            taskrun_flag: built.taskrun_flag,
            inline_enter_spent: false,
            size,
            submission_queue: UringQueueState::with_capacity(size * 4),
            name,
            allocator,
            stats: RingIoStats::default(),
            task_queue_stats: AHashMap::new(),
            source_map,
            in_kernel: 0,
            eventfd_pending_sqes: 0,
            persistent_in_kernel: 0,
            throttle_epoch: 1,
            deferred_throttle_checks: Vec::new(),
            deferred_wakes: Vec::new(),
            #[cfg(test)]
            enter_count: 0,
        })
    }

    /// Builds a `COOP_TASKRUN | TASKRUN_FLAG` ring for unit tests exercising
    /// the `socket_ring` fallback path even on kernels where `DEFER_TASKRUN`
    /// is available. Returns `Ok(None)` if the kernel rejects `COOP_TASKRUN |
    /// TASKRUN_FLAG` with `EINVAL`.
    #[cfg(test)]
    fn new_coop_taskrun_for_test(
        size: usize,
        name: &'static str,
        allocator: Rc<UringBufferAllocator>,
        source_map: Rc<RefCell<SourceMap>>,
    ) -> io::Result<Option<Self>> {
        check_uring_support()?;
        type Attempt = fn(u32) -> io::Result<Option<BuiltSleepableRing>>;
        let attempts: &[Attempt] = &[
            |entries| {
                Ok(Some(BuiltSleepableRing {
                    ring: IoUring::builder()
                        .setup_single_issuer()
                        .setup_coop_taskrun()
                        .setup_taskrun_flag()
                        .build(entries)?,
                    cooperative: false,
                    taskrun_flag: true,
                }))
            },
            |entries| {
                Ok(Some(BuiltSleepableRing {
                    ring: IoUring::builder()
                        .setup_coop_taskrun()
                        .setup_taskrun_flag()
                        .build(entries)?,
                    cooperative: false,
                    taskrun_flag: true,
                }))
            },
            |_| Ok(None),
        ];
        let Some(built) = build_ring_with_fallbacks(size as u32, attempts)? else {
            return Ok(None);
        };
        debug_assert!(
            !built.ring.params().is_setup_sqpoll(),
            "COOP_TASKRUN and DEFER_TASKRUN are mutually exclusive with IORING_SETUP_SQPOLL"
        );
        debug_assert!(!built.cooperative && built.taskrun_flag);
        Ok(Some(SleepableRing {
            ring: built.ring,
            provided_buffers: None,
            cooperative: built.cooperative,
            taskrun_flag: built.taskrun_flag,
            inline_enter_spent: false,
            size,
            submission_queue: UringQueueState::with_capacity(size * 4),
            name,
            allocator,
            stats: RingIoStats::default(),
            task_queue_stats: AHashMap::new(),
            source_map,
            in_kernel: 0,
            eventfd_pending_sqes: 0,
            persistent_in_kernel: 0,
            throttle_epoch: 1,
            deferred_throttle_checks: Vec::new(),
            deferred_wakes: Vec::new(),
            enter_count: 0,
        }))
    }

    /// Whether the kernel has overflowed CQEs waiting for an
    /// `io_uring_enter(GETEVENTS)` to flush into the completion ring.
    #[inline]
    fn has_cq_overflow(&mut self) -> bool {
        self.ring.submission().cq_overflow()
    }

    /// Whether a `COOP_TASKRUN | TASKRUN_FLAG` ring has pending cooperative
    /// task work waiting for an `io_uring_enter(GETEVENTS)`.
    ///
    /// Never checks `IORING_SQ_TASKRUN` when [`Self::cooperative`] is true.
    #[inline]
    fn has_pending_taskrun(&mut self) -> bool {
        if !self.taskrun_flag {
            return false;
        }
        self.ring.submission().taskrun()
    }

    /// Whether an `io_uring_enter(GETEVENTS)` is needed to run cooperative
    /// task work or flush overflowed CQEs on this ring.
    #[inline]
    fn needs_getevents(&mut self) -> bool {
        self.has_pending_taskrun() || self.has_cq_overflow()
    }

    /// Whether this ring has zero in-flight kernel requests, zero queued
    /// submissions or cancellations, zero unsubmitted SQEs, zero unreaped CQEs,
    /// no pending task work / CQ overflow, and no deferred throttle checks or
    /// wakers. When true for `socket_ring`, no kernel event can arrive on it
    /// until user code on this thread enqueues a new request, so reactor passes
    /// and sleeps can bypass `socket_ring` and sleep directly on `main_ring`.
    #[inline]
    fn is_idle(&mut self) -> bool {
        self.in_kernel == 0
            && self.persistent_in_kernel == 0
            && self.submission_queue.borrow().is_empty()
            && self.waiting_kernel_submission() == 0
            && self.waiting_kernel_collection() == 0
            && !self.needs_getevents()
            && self.deferred_throttle_checks.is_empty()
            && self.deferred_wakes.is_empty()
    }

    /// Enters the kernel to run pending cooperative/deferred task work or drain
    /// a CQ overflow when [`Self::needs_getevents`] is true; costs zero
    /// syscalls otherwise.
    ///
    /// On `TASKRUN_FLAG` rings, loops while `IORING_SQ_TASKRUN` stays set and
    /// the CQ retains headroom so Linux's `io_run_local_work` per-enter cap
    /// (20/40 completions when `min_complete == 0`) does not throttle a busy
    /// executor to ~40 socket wakeups per preemption slice.
    fn flush_pending_taskrun(&mut self) -> io::Result<()> {
        if !self.needs_getevents() {
            return Ok(());
        }
        let cq_cap = self.ring.completion().capacity();
        let cq_headroom_limit = cq_cap.saturating_sub(64);
        for _ in 0..Self::MAX_TASKRUN_DRAIN_ITERS {
            self.enter_for_events()?;
            if !self.has_pending_taskrun() || self.has_cq_overflow() {
                break;
            }
            if self.waiting_kernel_collection() >= cq_headroom_limit {
                break;
            }
        }
        Ok(())
    }

    fn ring_fd(&self) -> RawFd {
        std::os::unix::io::AsRawFd::as_raw_fd(&self.ring)
    }

    /// Enters the kernel with nothing to submit and nothing to wait for, so
    /// a deferred ring's pending task work runs and its completions are
    /// posted. Loops while more deferred work remains (up to CQ headroom) so
    /// Linux's `io_run_local_work` 20/40 completion cap does not strand ready
    /// sockets until a later preemption slice. Does nothing on a plain ring,
    /// whose work the kernel runs on its own, or on a ring with no request in
    /// flight.
    fn run_deferred_work(&mut self) -> io::Result<()> {
        if !self.cooperative || self.in_kernel == 0 {
            return Ok(());
        }
        if self.taskrun_flag {
            return self.flush_pending_taskrun();
        }
        let cq_cap = self.ring.completion().capacity();
        let cq_headroom_limit = cq_cap.saturating_sub(64);
        for _ in 0..Self::MAX_TASKRUN_DRAIN_ITERS {
            let before = self.waiting_kernel_collection();
            self.enter_for_events()?;
            let delta = self.waiting_kernel_collection().saturating_sub(before);
            if delta < 20
                || self.has_cq_overflow()
                || self.waiting_kernel_collection() >= cq_headroom_limit
            {
                break;
            }
        }
        Ok(())
    }

    /// Pushes queued cancellations into the SQ without entering the kernel when
    /// the batch is small enough to coalesce safely with pending submissions.
    /// Returns `true` when `cancellations` is completely drained into the SQ.
    fn try_coalesce_cancellations(&mut self) -> bool {
        let cancels = self.submission_queue.borrow().cancellations.len();
        if cancels == 0 {
            return true;
        }
        if cancels <= Self::DEFER_CANCEL_COALESCE_MAX
            && self.waiting_kernel_submission() + cancels <= self.size
        {
            let q = self.submission_queue();
            let mut queue = q.borrow_mut();
            while matches!(self.submit_one_event(&mut queue.cancellations), Some(true)) {}
            return queue.cancellations.is_empty();
        }
        false
    }

    /// The entry of a reactor pass that cannot sleep. Skipped when a stream
    /// entered since the last pass, since that entry ran the work, unless
    /// the pass comes after a preempt slice, in which case the stream's
    /// entry is a slice old and a reply that landed behind it would wait a
    /// second slice beside a CPU-bound queue. A busy executor whose readers
    /// are all parked gets the entry, which is what keeps their arrivals
    /// surfacing without a sleep.
    ///
    /// A pass that may sleep enters instead at the last moment before it
    /// commits to sleeping, in [`Reactor::wait`]: deferred work is invisible
    /// until an entry, so anything that lands between an early entry and
    /// the decision would send the pass into a sleep that returns at once,
    /// after paying for it, the notifier's heavy membarrier, an IPI to every
    /// thread of the process under a global mutex, and two link polls. On
    /// eight executors with sixteen pipelined connections each that was a
    /// hundred times the readiness path's sleeps and 5% of the kernel's
    /// time.
    fn run_deferred_work_for_pass(&mut self, slice_expired: bool) -> io::Result<()> {
        if self.taskrun_flag {
            return self.run_deferred_work();
        }
        let spent = std::mem::replace(&mut self.inline_enter_spent, false);
        if spent && !slice_expired {
            return Ok(());
        }
        self.run_deferred_work()
    }

    /// A raw entry with nothing to submit, so the kernel runs deferred work or
    /// flushes `cq_overflow_list`; the only argument that needs care is the
    /// flags word, and it carries nothing the kernel reads memory through.
    /// Retries `EINTR` since `min_complete == 0` is non-blocking.
    fn enter_for_events(&mut self) -> io::Result<()> {
        loop {
            #[cfg(test)]
            {
                self.enter_count += 1;
            }
            // SAFETY: `to_submit == 0`, `min_complete == 0`, `flags == GETEVENTS`,
            // and `sig == None`, so the kernel reads no user-space pointers.
            match unsafe {
                self.ring
                    .submitter()
                    .enter::<libc::sigset_t>(0, 0, GETEVENTS, None)
            } {
                Ok(_) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(err)
                        .or_else(Reactor::busy_ok)
                        .or_else(Reactor::again_ok);
                }
            }
        }
    }

    /// The one entry a stream reaping inline may make between two passes,
    /// when the completion queue is empty: it runs whatever the kernel has
    /// deferred, so a reply already in the socket is seen on the first
    /// poll. A second empty poll before the next pass enters nothing.
    fn run_deferred_work_once(&mut self) -> io::Result<()> {
        if self.taskrun_flag {
            return self.run_deferred_work();
        }
        if self.inline_enter_spent || !self.ring.completion().is_empty() {
            return Ok(());
        }
        self.inline_enter_spent = true;
        self.run_deferred_work()
    }

    /// Drains residual `DEFER_TASKRUN` local task work after submitting
    /// `submitted` cancellation SQEs so every cancelled multishot request
    /// releases its kernel `struct file` reference immediately even when
    /// `io_run_local_work` hits its 20/40 completion cap.
    fn drain_cooperative_cancel_work(&mut self, submitted: usize, cq_before: usize) {
        if !self.cooperative || submitted == 0 {
            return;
        }
        if self.taskrun_flag {
            for _ in 0..64 {
                if !self.has_pending_taskrun() || self.has_cq_overflow() {
                    break;
                }
                if self.enter_for_events().is_err() {
                    break;
                }
            }
            return;
        }
        let delta = self.waiting_kernel_collection().saturating_sub(cq_before);
        if (delta < submitted.saturating_mul(2) || delta >= 20) && !self.has_cq_overflow() {
            for _ in 0..64 {
                let before = self.waiting_kernel_collection();
                if self.enter_for_events().is_err() {
                    break;
                }
                let step = self.waiting_kernel_collection().saturating_sub(before);
                if step == 0 || self.has_cq_overflow() {
                    break;
                }
            }
        }
    }

    /// Reaps one CQE, either waking its waiters immediately or deferring them
    /// into [`Self::deferred_wakes`] (safe when wakers must not run inline,
    /// such as on `into_raw_fd()` or `LocalExecutor::run` exit).
    fn consume_one_event_inner(&mut self, defer_wakes: bool) -> Option<bool> {
        let source_map = self.source_map.clone();
        let throttle_epoch = self.throttle_epoch;
        let cqe = self.ring.completion().next();
        process_one_event(
            cqe,
            |source| match source.source_type {
                SourceType::LinkRings => Some(()),
                _ => None,
            },
            |mut src, res| {
                record_stats(self, &mut src, &res);
                if let SourceType::ForeignNotifier(_, installed) = &mut src.source_type {
                    *installed = false;
                    debug_assert_eq!(self.eventfd_pending_sqes, 0);
                }
                res
            },
            source_map,
            throttle_epoch,
        )
        .map(|processed| {
            if processed.retired {
                self.in_kernel -= 1;
                if processed.was_poll_multi {
                    self.persistent_in_kernel = self.persistent_in_kernel.saturating_sub(1);
                }
            }
            if let Some(id) = processed.deferred_throttle {
                self.deferred_throttle_checks.push(id);
            }
            if defer_wakes {
                if !matches!(processed.waiters, super::TakenWaiters::None) {
                    self.deferred_wakes.push(processed.waiters);
                }
                false
            } else {
                super::wake_all(processed.waiters)
            }
        })
    }

    /// Reaps available CQEs and overflow entries without invoking any wakers,
    /// storing any live waiters in [`Self::deferred_wakes`] for the next
    /// reactor pass so drop bursts never overflow the CQ and terminate live
    /// multishot requests.
    fn consume_completion_queue_defer_wakes(&mut self) -> usize {
        let mut completed = 0;
        loop {
            while self.consume_one_event_inner(true).is_some() {
                completed += 1;
            }
            if !self.has_cq_overflow() {
                break;
            }
            if self.enter_for_events().is_err() || self.waiting_kernel_collection() == 0 {
                break;
            }
        }
        completed
    }

    /// This function prepares a timer that fires unconditionally after a
    /// certain duration. The timer is added at the front of the queue such
    /// that it will be the first SQE submitted the next time we enter the
    /// latency ring. A duration a timespec cannot hold, such as
    /// `Duration::MAX`, saturates to `TimeSpec64::MAX` and never fires.
    fn prepare_latency_preemption_timer(&mut self, d: Duration) -> Source {
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::from_duration(d), 0),
            None,
            None,
        );
        let op = match &*source.source_type() {
            SourceType::Timeout(ts, events) => UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events),
            _ => unreachable!(),
        };

        self.submission_queue()
            .borrow_mut()
            .submissions
            .push_front(UringDescriptor {
                args: op,
                fd: -1,
                flags: squeue::Flags::empty(),
                user_data: to_user_data(
                    self.source_map
                        .borrow_mut()
                        .add_source(&source, self.submission_queue.clone()),
                ),
            });
        source
    }

    /// This function prepares a timer that fires only after a given number of
    /// CQEs are available on the main ring. This timer is linked with a write
    /// to the latency ring's event fd such that this timer triggers a
    /// preemption via the latency ring.
    fn prepare_throughput_preemption_timer(&mut self, min_events: u32, event_fd: RawFd) -> Source {
        assert!(min_events >= 1, "min_events should be at least 1");
        let timer_source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::Max, min_events),
            None,
            None,
        );

        const EVENTFD_WAKEUP: &[u64; 1] = &[1u64; 1];
        let write_op = UringDescriptor {
            fd: event_fd,
            flags: squeue::Flags::empty(),
            user_data: 0,
            args: UringOpDescriptor::Write(EVENTFD_WAKEUP as *const u64 as _, 8, 0),
        };

        let op = match &*timer_source.source_type() {
            SourceType::Timeout(ts, events) => UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events),
            _ => unreachable!(),
        };
        let queue = self.submission_queue();
        queue.borrow_mut().submissions.push_front(write_op);
        queue.borrow_mut().submissions.push_front(UringDescriptor {
            args: op,
            fd: -1,
            flags: squeue::Flags::IO_LINK,
            user_data: to_user_data(
                self.source_map
                    .borrow_mut()
                    .add_source(&timer_source, queue.clone()),
            ),
        });
        timer_source
    }

    /// Now must wait on the `eventfd` in case someone wants to wake us up.
    /// If we can't then we can't sleep and will just bail immediately.
    ///
    /// The read targets the eventfd source's own buffer, which the
    /// `SourceMap` keeps alive until the completion is reaped. The
    /// `is_full()` check above means the push cannot fail.
    ///
    /// Once pushed, the read is installed whether or not the submit here
    /// succeeds: an entry the kernel did not take stays in the ring and goes
    /// out with the next submit, and the ring cannot sleep until it has.
    /// Calling it uninstalled would queue a second read into the same buffer.
    fn install_eventfd(&mut self, eventfd_src: &Source) -> bool {
        self.install_eventfd_inner(eventfd_src, true)
    }

    /// Queues the `eventfd` read SQE on this ring, optionally deferring
    /// `submit_sqes()` so callers about to call [`Self::sleep_direct`] can
    /// submit the read and wait in a single `io_uring_enter`.
    fn install_eventfd_inner(&mut self, eventfd_src: &Source, submit: bool) -> bool {
        if !self.ring.submission().is_full() {
            let op = UringDescriptor {
                fd: eventfd_src.raw(),
                flags: squeue::Flags::empty(),
                user_data: to_user_data(
                    self.source_map
                        .borrow_mut()
                        .add_source(eventfd_src, self.submission_queue.clone()),
                ),
                args: UringOpDescriptor::Read(0, 8),
            };

            let entry = fill_sqe(&op, |_| None, &mut self.source_map.borrow_mut());
            unsafe {
                self.ring
                    .submission()
                    .push(&entry)
                    .expect("submission queue was checked to have room");
            }
            self.eventfd_pending_sqes = self.ring.submission().len();

            match &mut *eventfd_src.source_type_mut() {
                SourceType::ForeignNotifier(_, installed) => *installed = true,
                _ => unreachable!("Expected ForeignNotifier source type"),
            }
            if submit {
                let _ = self.submit_sqes();
            }
            true
        } else {
            false
        }
    }

    /// Whether `eventfd_src` is installed and its read SQE has actually been
    /// submitted to the kernel (not still queued in the SQ after a deferred
    /// install or transient submit failure).
    #[inline]
    fn is_eventfd_submitted(&self, eventfd_src: &Source) -> bool {
        eventfd_src.is_installed().unwrap() && self.eventfd_pending_sqes == 0
    }

    /// Submits a single standalone absolute `IORING_OP_TIMEOUT`
    /// (`IORING_TIMEOUT_ABS` on `CLOCK_MONOTONIC`) directly to this ring when
    /// its kernel SQ is empty and has room, used to promote a lazy preemption
    /// timer mid-slice without draining unrelated queued submissions, drifting
    /// across a deschedule, or risking partial-submit ambiguity.
    ///
    /// `abs_monotonic` must fit in `TimeSpec64` without saturating (verified by
    /// the caller). Returns `Some(src)` only if the kernel accepted this exact
    /// timeout SQE (`submit_sqes() == Ok(1)`). On transient submit failures
    /// (`EBUSY`, `EAGAIN`, `EINTR`), drops `src` (queueing cancellation for the
    /// next reactor pass) and leaves `waiting_kernel_submission() == 1` so
    /// further promotion attempts during the same slice become no-ops instead
    /// of accumulating duplicate timeouts.
    fn try_submit_timeout_direct_abs(&mut self, abs_monotonic: Duration) -> Option<Source> {
        if self.waiting_kernel_submission() != 0 || self.ring.submission().is_full() {
            return None;
        }
        let Ok(mut source_map) = self.source_map.try_borrow_mut() else {
            return None;
        };
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::from_duration(abs_monotonic), 0),
            None,
            None,
        );
        let op = match &*source.source_type() {
            SourceType::Timeout(ts, events) => {
                UringOpDescriptor::TimeoutAbs(ts.as_raw_ptr(), *events)
            }
            _ => unreachable!(),
        };
        let id = source_map.add_source(&source, self.submission_queue.clone());
        let desc = UringDescriptor {
            args: op,
            fd: -1,
            flags: squeue::Flags::empty(),
            user_data: to_user_data(id),
        };
        let entry = fill_sqe(&desc, |_| None, &mut source_map);
        drop(source_map);
        source
            .inner
            .borrow_mut()
            .enqueued
            .as_mut()
            .expect("source was just added to source_map")
            .status = EnqueuedStatus::Dispatched;
        // SAFETY: `self.ring.submission().is_full()` was checked above so the
        // SQ has room for `entry`. `entry` carries `ts.as_raw_ptr()` from
        // `TimeoutSpec::Pinned`, and `source_map` retains a strong
        // `Pin<Rc<RefCell<InnerSource>>>` clone until the timeout's CQE retires
        // the source (or ring teardown drops `self.ring` before `source_map`),
        // so the pinned timespec stays valid even if `submit_sqes()` fails,
        // `drop(source)` queues cancellation, and the SQE remains pending in
        // the SQ until a later pass submits it.
        unsafe {
            self.ring
                .submission()
                .push(&entry)
                .expect("submission queue was checked to have room");
        }
        match self.submit_sqes() {
            Ok(1) => Some(source),
            _ => {
                drop(source);
                None
            }
        }
    }

    /// Sleeps directly on this ring (used for `latency_ring` when all other
    /// rings have zero in-flight or queued operations), submitting any pending
    /// SQEs (such as a freshly queued `eventfd` read or `user_timer`) and
    /// waiting for at least one completion in a single `io_uring_enter`.
    ///
    /// Returns `Ok(true)` if the wait succeeded, or `Ok(false)` if the wait
    /// returned a transient error (`EBUSY`, `EAGAIN`, `EINTR`, or an injected
    /// test failure) or failed to submit all pending SQEs.
    fn sleep_direct(&mut self) -> io::Result<bool> {
        let pending = self.waiting_kernel_submission();
        #[cfg(test)]
        if let Some(err) = sys::test_support::take_submit_failure(self.name) {
            let _ = Err::<usize, _>(err)
                .or_else(Reactor::busy_ok)
                .or_else(Reactor::again_ok)
                .or_else(Reactor::intr_ok)?;
            return Ok(false);
        }
        #[cfg(test)]
        {
            self.enter_count += 1;
        }
        match self.ring.submit_and_wait(1) {
            Ok(submitted) => {
                self.in_kernel += submitted;
                self.eventfd_pending_sqes = self.eventfd_pending_sqes.saturating_sub(submitted);
                Ok(pending == 0 || submitted == pending)
            }
            Err(err) => {
                let _ = Err::<usize, _>(err)
                    .or_else(Reactor::busy_ok)
                    .or_else(Reactor::again_ok)
                    .or_else(Reactor::intr_ok)?;
                Ok(false)
            }
        }
    }

    /// Sleeps until an event arrives, by preparing an SQE that polls the link
    /// source and links the two rings.
    ///
    /// We have now prepared the SQE that links the two rings; we need to
    /// submit it successfully to be able to safely sleep. If we fail to
    /// submit the `SQE` that links the rings, we can't sleep: waiting here is
    /// unsafe because we could end up waiting much longer than needed.
    ///
    /// The entry stays queued. io-uring can't rewrite a pushed entry and
    /// doesn't need to: it goes out with the next submit and its completion
    /// retires the source. Wakes nobody, costs a spurious CQE.
    ///
    /// On success the rings are linked. Goodnight!
    ///
    /// Can't link rings because we ran out of `CQE`s? Just can't sleep.
    /// Submit what we have; once we're out of here we'll consume them and at
    /// some point will be able to sleep again.
    ///
    /// The polls target the other rings' fds, which outlive this reactor,
    /// and the room check above means the pushes cannot fail.
    fn sleep(&mut self, links: &[Source]) -> io::Result<usize> {
        assert_eq!(
            self.waiting_kernel_submission(),
            0,
            "sleeping with pending SQEs"
        );
        let room = {
            let sq = self.ring.submission();
            sq.capacity() - sq.len()
        };
        if room >= links.len() {
            for link in links {
                let op = UringDescriptor {
                    fd: link.raw(),
                    flags: squeue::Flags::empty(),
                    user_data: to_user_data(
                        self.source_map
                            .borrow_mut()
                            .add_source(link, self.submission_queue.clone()),
                    ),
                    args: UringOpDescriptor::PollAdd(common_flags() | read_flags()),
                };
                let entry = fill_sqe(&op, DmaBuffer::new, &mut self.source_map.borrow_mut());
                unsafe {
                    self.ring
                        .submission()
                        .push(&entry)
                        .expect("submission queue was checked to have room");
                }
                link.inner
                    .borrow_mut()
                    .enqueued
                    .as_mut()
                    .expect("the source was added to the map above")
                    .status = EnqueuedStatus::Dispatched;
            }

            #[cfg(test)]
            {
                self.enter_count += 1;
            }
            let submitted = self
                .ring
                .submit_and_wait(1)
                .or_else(Reactor::busy_ok)
                .or_else(Reactor::again_ok)
                .or_else(Reactor::intr_ok)?;
            self.in_kernel += submitted;
            self.eventfd_pending_sqes = self.eventfd_pending_sqes.saturating_sub(submitted);
            if submitted != links.len() {
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                Ok(1)
            }
        } else {
            self.submit_sqes()
                .or_else(Reactor::busy_ok)
                .or_else(Reactor::again_ok)
                .or_else(Reactor::intr_ok)
        }
    }
    /// Advances [`Self::throttle_epoch`] and rechecks over-ceiling multishot
    /// sources whose waiting reader was woken in the previous turn. If a woken
    /// reader drained its arrivals, its source stays armed; if the waker was
    /// stale (an abandoned read) or the reader left more than `ceiling` bytes
    /// queued, cancels the multishot request now so no further arrivals
    /// consume shared buffers.
    ///
    /// Returns `true` if at least one cancellation was queued.
    fn recheck_deferred_throttles(&mut self) -> bool {
        self.throttle_epoch = self.throttle_epoch.wrapping_add(1);
        if self.throttle_epoch == 0 {
            self.throttle_epoch = 1;
        }
        if self.deferred_throttle_checks.is_empty() {
            return false;
        }
        let mut cancelled = false;
        let source_map = self.source_map.borrow();
        for id in self.deferred_throttle_checks.drain(..) {
            let Some(src) = source_map.get(id) else {
                continue;
            };
            let mut inner = src.borrow_mut();
            let should_cancel = match &mut inner.source_type {
                SourceType::RecvMulti(state) => {
                    if !state.pending_throttle_check {
                        false
                    } else {
                        state.pending_throttle_check = false;
                        if state.armed && !state.throttled && state.queued() > state.ceiling {
                            state.throttled = true;
                            true
                        } else {
                            false
                        }
                    }
                }
                _ => false,
            };
            if should_cancel {
                if let Some(EnqueuedSource { id, queue, status }) = inner.enqueued.as_ref() {
                    if *status == EnqueuedStatus::Dispatched {
                        queue.borrow_mut().cancel_request(*id);
                        cancelled = true;
                    }
                }
            }
        }
        cancelled
    }
}

impl UringCommon for SleepableRing {
    fn name(&self) -> &'static str {
        self.name
    }

    fn io_stats_mut(&mut self) -> &mut RingIoStats {
        &mut self.stats
    }

    fn io_stats_for_task_queue_mut(&mut self, handle: TaskQueueHandle) -> &mut RingIoStats {
        self.task_queue_stats.entry(handle).or_default()
    }

    fn submitter(&mut self) -> io_uring::Submitter<'_> {
        self.ring.submitter()
    }

    fn may_rush(&self) -> bool {
        false
    }

    /// Enters the kernel whenever SQEs wait for submission, cooperative task
    /// work is flagged, or a CQ overflow needs `IORING_ENTER_GETEVENTS`.
    fn needs_kernel_enter(&mut self) -> bool {
        self.waiting_kernel_submission() > 0 || self.needs_getevents()
    }

    fn can_sleep(&mut self) -> bool {
        self.submission_queue.borrow().is_empty()
            && self.waiting_kernel_submission() == 0
            && self.waiting_kernel_collection() == 0
            && !self.needs_getevents()
            && self.deferred_throttle_checks.is_empty()
            && self.deferred_wakes.is_empty()
    }

    fn waiting_kernel_submission(&mut self) -> usize {
        self.ring.submission().len()
    }

    fn in_kernel(&self) -> usize {
        self.in_kernel
    }

    fn waiting_kernel_collection(&mut self) -> usize {
        self.ring.completion().len()
    }

    fn submission_queue(&mut self) -> ReactorQueue {
        self.submission_queue.clone()
    }

    /// A deferred ring asks for events on every entry, since nothing it
    /// completes is posted otherwise; a submit-only entry would leave a
    /// cancelled timeout counted as in flight and the ring unable to sleep.
    /// The raw entry submits exactly the entries pushed, which `submit`
    /// would have done the same way.
    fn submit_sqes(&mut self) -> io::Result<usize> {
        #[cfg(test)]
        if let Some(err) = sys::test_support::take_submit_failure(self.name) {
            return Err(err);
        }
        #[cfg(test)]
        {
            self.enter_count += 1;
        }
        let x = if self.cooperative || self.needs_getevents() {
            let to_submit = self.ring.submission().len() as u32;
            // SAFETY: `to_submit` matches the entries already pushed into this
            // ring's SQ, `min_complete == 0`, `flags == GETEVENTS`, and `sig ==
            // None`, so no user-space pointer is passed to `io_uring_enter`.
            unsafe {
                self.ring
                    .submitter()
                    .enter::<libc::sigset_t>(to_submit, 0, GETEVENTS, None)?
            }
        } else {
            self.ring.submit()?
        };
        self.in_kernel += x;
        self.eventfd_pending_sqes = self.eventfd_pending_sqes.saturating_sub(x);
        Ok(x)
    }

    /// Reaps all available CQEs (first draining any waiters deferred during
    /// `Drop`-time overflow prevention) and, if `IORING_SQ_CQ_OVERFLOW` is set,
    /// keeps entering with `GETEVENTS` until `cq_overflow_list` has been
    /// drained.
    fn consume_completion_queue(&mut self, woke: &mut usize) -> usize {
        if !self.deferred_wakes.is_empty() {
            for waiters in std::mem::take(&mut self.deferred_wakes) {
                if super::wake_all(waiters) {
                    *woke += 1;
                }
            }
        }
        let mut completed = 0;
        loop {
            loop {
                match self.consume_one_event() {
                    None => break,
                    Some(false) => completed += 1,
                    Some(true) => {
                        completed += 1;
                        *woke += 1;
                    }
                }
            }
            if !self.has_cq_overflow() {
                break;
            }
            if self.enter_for_events().is_err() || self.waiting_kernel_collection() == 0 {
                break;
            }
        }
        completed
    }

    /// As above: reap first, then borrow `self` in the post-process closure.
    fn consume_one_event(&mut self) -> Option<bool> {
        self.consume_one_event_inner(false)
    }

    fn flush_cancellations(&mut self, woke: &mut usize) {
        if self.cooperative {
            if !self.try_coalesce_cancellations() {
                let _ = Reactor::flush_post_consume_cancellations(self, woke);
            }
            return;
        }
        let mut cnt = 0;
        loop {
            if self.consume_cancellation_queue().is_ok()
                && self.submission_queue().borrow().cancellations.is_empty()
            {
                break;
            }
            self.consume_completion_queue(woke);
            cnt += 1;
            if cnt > 1_000_000 {
                panic!(
                    "failed to flush cancellations for {} ring (cnt={cnt}, waiting={})",
                    self.name(),
                    self.waiting_kernel_submission()
                );
            }
        }
        self.consume_completion_queue(woke);
    }

    fn poll(&mut self, woke: &mut usize) -> io::Result<()> {
        if self.cooperative {
            if !self.submission_queue.borrow().cancellations.is_empty() {
                self.flush_cancellations(woke);
            }
        } else {
            self.consume_cancellation_queue()
                .or_else(Reactor::busy_ok)
                .or_else(Reactor::again_ok)
                .or_else(Reactor::intr_ok)?;
        }
        self.consume_submission_queue()
            .or_else(Reactor::busy_ok)
            .or_else(Reactor::again_ok)
            .or_else(Reactor::intr_ok)?;
        self.flush_pending_taskrun()?;
        self.consume_completion_queue(woke);
        Ok(())
    }

    fn submit_one_event(&mut self, queue: &mut VecDeque<UringDescriptor>) -> Option<bool> {
        submit_event_chain(
            &mut self.source_map.borrow_mut(),
            &mut self.ring,
            self.allocator.clone(),
            queue,
            self.size,
            Some(&mut self.persistent_in_kernel),
        )
    }
}

/// Outcome of converting an `Instant` deadline to an absolute `CLOCK_MONOTONIC`
/// timestamp for `IORING_OP_TIMEOUT | IORING_TIMEOUT_ABS`.
enum MonotonicDeadline {
    At(Duration),
    Expired,
    Unavailable,
}

/// Pairs the lazily created socket `SleepableRing` with direct handles to its
/// submission queue and optional provided-buffer ring so `poll_ready_multi` and
/// `recv_buffers` can run without borrowing `RefCell<SleepableRing>` (for
/// example from an inline-polling completion waker).
struct SocketRingSlot {
    ring: RefCell<SleepableRing>,
    queue: ReactorQueue,
    provided_buffers: Option<Rc<RefCell<ProvidedBuffers>>>,
}

pub(crate) struct Reactor {
    /// FIXME: it is starting to feel we should clean this up to a Inner pattern
    main_ring: RefCell<SleepableRing>,
    /// Direct handle to `main_ring`'s submission queue so `poll_ready_multi`'s
    /// fallback path can enqueue without borrowing `main_ring`.
    main_queue: ReactorQueue,
    latency_ring: RefCell<SleepableRing>,
    poll_ring: RefCell<PollRing>,
    /// Multishot socket operations (`RecvMulti` and `PollMulti`) on a ring that
    /// defers its task work (`SINGLE_ISSUER | DEFER_TASKRUN`), avoiding
    /// per-packet `TIF_NOTIFY_SIGNAL` interrupts while letting arrivals
    /// coalesce in the kernel. Built eagerly when the executor asked for
    /// receive buffers, or lazily on the first `PollMulti` socket (with
    /// `TASKRUN_FLAG` so idle keep-alive sockets pay zero enters per pass).
    socket_ring: OnceCell<SocketRingSlot>,
    /// Latched on permanent (non-transient) lazy `socket_ring` setup failure so
    /// later sockets fall back directly to `main_ring` without retrying
    /// `io_uring_setup`. Transient `EMFILE`/`ENFILE`/`ENOMEM` errors leave this
    /// false so later sockets can retry once pressure clears.
    socket_ring_disabled: Cell<bool>,
    /// Shared DMA buffer allocator retained so [`Self::ensure_socket_ring`] can
    /// lazily initialize [`Self::socket_ring`].
    allocator: Rc<UringBufferAllocator>,

    latency_preemption_timeout_src: Cell<Option<Source>>,
    /// What [`Self::latency_preemption_timeout_src`] was armed for, so an
    /// unchanged request can keep it rather than cancel it and install an
    /// identical one.
    latency_preemption_armed_for: Cell<Option<Duration>>,
    /// When the preempt timer armed for
    /// [`Self::latency_preemption_armed_for`] fires, if an `Instant` can say.
    /// Read only while that is set, so that registering a latency timer can
    /// tell without reading the clock whether a pass comes before it.
    latency_preemption_fires_by: Cell<Option<Instant>>,
    /// Userspace deadline for a lazily-armed preemption timer. Avoids arming
    /// and cancelling a kernel `IORING_OP_TIMEOUT` on short wake-handle-park
    /// bursts while promoting to a real kernel timeout after
    /// [`LAZY_PREEMPT_PROMOTE_CHECKS`] polls so sustained slices keep the 2 ns
    /// CQ-ring check.
    lazy_preempt_deadline: Cell<Option<Instant>>,
    lazy_preempt_checks: Cell<u8>,
    lazy_preempt_expired: Cell<bool>,
    /// A timeout for the earliest timer registered from a `Latency::Matters`
    /// queue. Timers live in a wheel that only a reactor pass reads, so
    /// without it a task holding the CPU would learn that such a timer came
    /// due only when its slice ended. On the latency ring, it makes
    /// `need_preempt` true at the deadline instead.
    latency_timer_src: Cell<Option<Source>>,
    /// The deadline [`Self::latency_timer_src`] was armed for, so that it is
    /// kept until it fires or another deadline is wanted.
    latency_timer_armed_for: Cell<Option<Instant>>,
    /// Whether a latency timer was registered while `wait` held the latency
    /// ring, so that it could not be armed then.
    latency_timer_deferred: Cell<bool>,
    /// Whether a pass gave up a latency timeout that had fired, which
    /// [`Self::latency_timer_fired`] then still reports.
    latency_timer_reaped: Cell<bool>,
    /// Whether a registration armed the latency timeout since the pass began,
    /// so possibly after the pass read the wheel.
    latency_timer_hastened: Cell<bool>,
    /// A latency deadline the pass left unarmed as further away than the
    /// preempt timer, for the preempt timer's re-arm to look at again.
    latency_timer_beyond: Cell<Option<Instant>>,
    throughput_preemption_timeout_src: Cell<Option<Source>>,

    /// The main and latency rings' fds. With a socket ring the reactor
    /// sleeps in it, since its deferred work wakes only its own submitter
    /// and never a poller of its fd, and watches the other two from there;
    /// without one it sleeps in the main ring watching the latency ring.
    link_fds: [RawFd; 2],

    /// This keeps the `eventfd` alive. Drop will close it when we're done
    notifier: Arc<sys::SleepNotifier>,
    /// This is the source used to handle the notifications into the ring.
    /// It is reused, unlike the timeout src, because it is possible and likely
    /// that it will be in the ring through many calls to the reactor loop. It only ever gets
    /// completed if this reactor is woken up from another one
    eventfd_src: Source,
    source_map: Rc<RefCell<SourceMap>>,

    blocking_thread: BlockingThreadPool,

    rings_depth: usize,

    /// Set once the kernel has rejected the multishot receive flag.
    recv_multi_refused: Cell<bool>,
    /// Set once the kernel has rejected the bundle flag (before 6.10), after
    /// which multishot receives are armed one buffer per completion.
    bundle_refused: Cell<bool>,
    /// Multishot receives that ended because the buffers ran out, since the
    /// stats were last taken.
    recv_buffers_exhausted: Cell<u64>,
    /// What is recorded as a consumer takes a result, since the stats were
    /// last taken, for the main ring and the poll ring: the reads served by
    /// sharing another consumer's read, and the latencies. They are kept
    /// apart from the rings so that a result can be taken while a ring is
    /// borrowed.
    main_results: RefCell<ResultStats>,
    poll_results: RefCell<ResultStats>,
}

#[derive(Default)]
struct ResultStats {
    all: RingIoStats,
    task_queues: AHashMap<usize, RingIoStats>,
}

impl ResultStats {
    /// Moves what was recorded for every queue into `ring`.
    fn take_all_into(&mut self, ring: &mut RingIoStats) {
        Self::take_into(&mut self.all, ring);
    }

    /// Moves what was recorded for the task queue of index `queue` into
    /// `ring`, which is made if the queue has no other stats.
    fn take_queue_into(&mut self, queue: usize, ring: &mut Option<RingIoStats>) {
        if let Some(reused) = self.task_queues.get_mut(&queue) {
            Self::take_into(reused, ring.get_or_insert_with(Default::default));
        }
    }

    /// A ring records no latency itself, so its empty sketches change places
    /// with the recorded ones.
    fn take_into(results: &mut RingIoStats, ring: &mut RingIoStats) {
        ring.file_deduped_reads += std::mem::take(&mut results.file_deduped_reads);
        ring.file_deduped_bytes_read += std::mem::take(&mut results.file_deduped_bytes_read);
        std::mem::swap(
            &mut ring.pre_reactor_io_scheduler_latency_us,
            &mut results.pre_reactor_io_scheduler_latency_us,
        );
        std::mem::swap(&mut ring.io_latency_us, &mut results.io_latency_us);
        std::mem::swap(
            &mut ring.post_reactor_io_scheduler_latency_us,
            &mut results.post_reactor_io_scheduler_latency_us,
        );
    }
}

pub(crate) fn common_flags() -> PollFlags {
    PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL
}

/// Epoll flags for all possible readability events.
pub(crate) fn read_flags() -> PollFlags {
    PollFlags::POLLIN | PollFlags::POLLPRI
}

macro_rules! consume_rings {
    (into $woke:expr; $( $ring:expr ),+ ) => {{
        let mut consumed = 0;
        $(
            consumed += $ring.consume_completion_queue($woke);
        )*
        consumed
    }}
}
macro_rules! flush_cancellations {
    (into $output:expr; $( $ring:expr ),+ ) => {{
        $(
            $ring.flush_cancellations($output);
        )*
    }}
}

macro_rules! flush_rings {
    ($( $ring:expr ),+ ) => {{
        let mut ret = 0;
        $(
            ret += $ring.consume_submission_queue()
                .or_else(Reactor::busy_ok)
                .or_else(Reactor::again_ok)
                .or_else(Reactor::intr_ok)?;
        )*
        io::Result::Ok(ret)
    }}
}

fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

/// Evidence that the rings have just been drained, and that nothing has run
/// since which could change what the preempt timer should be.
///
/// Not `Copy` or `Clone` on purpose. Anything that invalidates it takes it by
/// value, so the reading that depends on it cannot be moved above them without
/// failing to compile. Parking invalidates it, as do the remote channels
/// drained on the way into a park.
#[must_use]
struct Settled(());

/// What the keep-or-rearm decision reads about the latency preemption timer.
///
/// Gathered at one point because a ring drain, work arriving from another
/// executor, or a park can each invalidate either field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreemptObservation {
    /// What the held timer is armed for.
    ///
    /// `None` covers holding nothing and holding one that has already fired,
    /// which the decision treats alike: a fired timer has had its completion
    /// consumed and will never wake anyone again.
    armed_for: Option<Duration>,
    /// What the executor asks for now.
    wanted: Option<Duration>,
}

/// What to do with the latency preemption timer at the end of a `wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreemptAction {
    /// Leave what is held alone.
    Leave,
    /// Replace what is held with a fresh timer for this duration.
    Rearm(Duration),
}

impl PreemptObservation {
    /// Leaves a timer still armed for exactly what is wanted, and rearms
    /// otherwise. With nothing wanted, a timer still held fires once and is
    /// given up on the next pass, one wasted wakeup.
    fn decide(self) -> PreemptAction {
        match self.wanted {
            None => PreemptAction::Leave,
            Some(wanted) if self.armed_for == Some(wanted) => PreemptAction::Leave,
            Some(wanted) => PreemptAction::Rearm(wanted),
        }
    }
}

/// The memlock limit below which a ring refused for memory is blamed on the
/// limit.
const MIN_MEMLOCK_LIMIT: u64 = 512 * 1024;

/// Names a low memlock limit as the cause of a ring refused for memory.
///
/// Kernels before 5.12 charge the rings themselves to `RLIMIT_MEMLOCK` and
/// refuse one with a bare `ENOMEM` once it is spent. Later kernels charge
/// the memory cgroup instead, so the limit is consulted only once setup has
/// failed, and never stops an executor that could start.
fn ring_setup_error(err: io::Error) -> GlommioError<()> {
    if err.kind() == io::ErrorKind::OutOfMemory {
        if let Ok((limit, _)) = Resource::MEMLOCK.get() {
            if limit < MIN_MEMLOCK_LIMIT {
                return GlommioError::ReactorError(ReactorErrorKind::MemLockLimit(
                    limit,
                    MIN_MEMLOCK_LIMIT,
                ));
            }
        }
    }
    err.into()
}

impl Reactor {
    /// Creates a new reactor.
    ///
    /// Always have at least some small amount of memory for the slab. The
    /// `register_buffers` calls are sound because `registry` borrows the
    /// allocator's arena, which lives as long as the reactor and therefore
    /// outlives the registration.
    pub(crate) fn new(
        notifier: Arc<sys::SleepNotifier>,
        mut io_memory: usize,
        ring_depth: usize,
        blocking_thread: BlockingThreadPool,
        recv_buffers: crate::executor::RecvBuffers,
    ) -> crate::Result<Reactor, ()> {
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        io_memory = std::cmp::max(align_up(io_memory, 4096), 65536);

        let allocator = Rc::new(UringBufferAllocator::new(io_memory));
        let registry = {
            let bytes = allocator.as_bytes();
            vec![libc::iovec {
                iov_base: bytes.as_ptr() as *mut libc::c_void,
                iov_len: bytes.len(),
            }]
        };

        let mut main_ring = SleepableRing::new(
            ring_depth,
            "main",
            allocator.clone(),
            source_map.clone(),
            SleepableRingKind::Main,
        )
        .map_err(ring_setup_error)?;
        let mut poll_ring = PollRing::new(ring_depth, allocator.clone(), source_map.clone())
            .map_err(ring_setup_error)?;
        let mut latency_ring = SleepableRing::new(
            ring_depth,
            "latency",
            allocator.clone(),
            source_map.clone(),
            SleepableRingKind::Latency,
        )
        .map_err(ring_setup_error)?;
        let socket_ring = if recv_buffers.count() > 0 {
            let mut socket_ring = SleepableRing::new(
                ring_depth,
                "socket",
                allocator.clone(),
                source_map.clone(),
                SleepableRingKind::Socket,
            )
            .map_err(ring_setup_error)?;
            match ProvidedBuffers::register(
                &socket_ring.ring,
                recv_buffers.count(),
                recv_buffers.size(),
            ) {
                Ok(buffers) => {
                    socket_ring.provided_buffers = Some(Rc::new(RefCell::new(buffers)));
                    Some(socket_ring)
                }
                Err(err) => {
                    warn!(
                        "this kernel takes no provided-buffer ring ({err}); buffered sockets \
                         will read without multishot receive"
                    );
                    None
                }
            }
        } else {
            None
        };

        match unsafe { main_ring.submitter().register_buffers(&registry) } {
            Err(x) => warn!("Error: registering buffers in the main ring. Skipping{x:#?}"),
            Ok(_) => match unsafe { poll_ring.submitter().register_buffers(&registry) } {
                Err(x) => {
                    warn!("Error: registering buffers in the poll ring. Skipping{x:#?}");
                    main_ring.submitter().unregister_buffers().unwrap();
                }
                Ok(_) => {
                    match unsafe { latency_ring.submitter().register_buffers(&registry) } {
                        Err(x) => {
                            warn!("Error: registering buffers in the poll ring. Skipping{x:#?}");
                            poll_ring.submitter().unregister_buffers().unwrap();
                            main_ring.submitter().unregister_buffers().unwrap();
                        }
                        Ok(_) => {
                            allocator.activate_registered_buffers(0);
                        }
                    };
                }
            },
        }

        let link_fds = [main_ring.ring_fd(), latency_ring.ring_fd()];

        let eventfd_src = Source::new(
            IoRequirements::default(),
            notifier.eventfd_fd(),
            SourceType::ForeignNotifier(EventFdBuffer::new(), false),
            None,
            None,
        );

        if !eventfd_src.is_installed().unwrap() {
            latency_ring.install_eventfd(&eventfd_src);
        }

        let main_queue = main_ring.submission_queue();
        let socket_ring_cell = OnceCell::new();
        if let Some(mut ring) = socket_ring {
            let queue = ring.submission_queue();
            let provided_buffers = ring.provided_buffers.clone();
            let _ = socket_ring_cell.set(SocketRingSlot {
                ring: RefCell::new(ring),
                queue,
                provided_buffers,
            });
        }

        Ok(Reactor {
            main_ring: RefCell::new(main_ring),
            main_queue,
            latency_ring: RefCell::new(latency_ring),
            poll_ring: RefCell::new(poll_ring),
            socket_ring: socket_ring_cell,
            socket_ring_disabled: Cell::new(false),
            allocator,
            latency_preemption_timeout_src: Cell::new(None),
            latency_preemption_armed_for: Cell::new(None),
            latency_preemption_fires_by: Cell::new(None),
            lazy_preempt_deadline: Cell::new(None),
            lazy_preempt_checks: Cell::new(0),
            lazy_preempt_expired: Cell::new(false),
            latency_timer_src: Cell::new(None),
            latency_timer_armed_for: Cell::new(None),
            latency_timer_deferred: Cell::new(false),
            latency_timer_reaped: Cell::new(false),
            latency_timer_hastened: Cell::new(false),
            latency_timer_beyond: Cell::new(None),
            throughput_preemption_timeout_src: Cell::new(None),
            blocking_thread,
            link_fds,
            notifier,
            eventfd_src,
            source_map,
            rings_depth: ring_depth,
            recv_multi_refused: Cell::new(false),
            bundle_refused: Cell::new(false),
            recv_buffers_exhausted: Cell::new(0),
            main_results: RefCell::default(),
            poll_results: RefCell::default(),
        })
    }

    pub(crate) fn id(&self) -> usize {
        self.notifier.id()
    }

    pub(crate) fn ring_depth(&self) -> usize {
        self.rings_depth
    }

    /// The receive buffers lent to the kernel, as `(count, size)`, or `None`
    /// when there are none, by configuration or because the kernel refused.
    #[cfg(test)]
    pub(crate) fn provided_buffers(&self) -> Option<(usize, usize)> {
        self.recv_buffers().map(|b| {
            let b = b.borrow();
            (b.count(), b.size())
        })
    }

    /// Returns the initialized socket ring, if one exists.
    #[inline]
    fn socket_ring(&self) -> Option<&RefCell<SleepableRing>> {
        self.socket_ring.get().map(|slot| &slot.ring)
    }

    /// The ring of receive buffers multishot sources draw from, when the
    /// executor has one and the kernel has not refused the multishot flag.
    ///
    /// Reads the cached handle from [`SocketRingSlot`] without borrowing the
    /// underlying `RefCell<SleepableRing>`, so inline completion wakers (for
    /// example calling `buffered_with`) never panic on reentrant borrows.
    pub(crate) fn recv_buffers(&self) -> Option<Rc<RefCell<ProvidedBuffers>>> {
        if self.recv_multi_refused.get() {
            return None;
        }
        self.socket_ring
            .get()
            .and_then(|slot| slot.provided_buffers.clone())
    }

    /// Returns the socket ring's submission queue, initializing a
    /// `DEFER_TASKRUN | TASKRUN_FLAG` readiness ring lazily on first
    /// `PollMulti` socket use. Permanent setup failures latch
    /// [`Self::socket_ring_disabled`] so later sockets fall back directly to
    /// `main_ring`, while transient `EMFILE`/`ENFILE`/`ENOMEM` errors fall back
    /// for this socket only so later sockets can retry once pressure clears.
    /// Does not borrow `RefCell<SleepableRing>`, so inline completion wakers
    /// can re-arm `PollMulti` without reentrancy panics.
    fn ensure_socket_ring_queue(&self) -> Option<ReactorQueue> {
        if let Some(slot) = self.socket_ring.get() {
            return Some(Rc::clone(&slot.queue));
        }
        if self.socket_ring_disabled.get() {
            return None;
        }
        match SleepableRing::new(
            self.rings_depth,
            "socket",
            self.allocator.clone(),
            self.source_map.clone(),
            SleepableRingKind::PollSocket,
        ) {
            Ok(mut ring) => {
                let queue = ring.submission_queue();
                let _ = self.socket_ring.set(SocketRingSlot {
                    ring: RefCell::new(ring),
                    queue: Rc::clone(&queue),
                    provided_buffers: None,
                });
                Some(queue)
            }
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
                ) =>
            {
                None
            }
            Err(_) => {
                self.socket_ring_disabled.set(true);
                None
            }
        }
    }

    /// Remembers that this kernel answered a multishot receive with EINVAL,
    /// so no further stream tries one.
    pub(crate) fn refuse_recv_multi(&self) {
        self.recv_multi_refused.set(true);
    }

    /// Whether a new multishot receive should ask for bundled completions.
    pub(crate) fn recv_multi_bundles(&self) -> bool {
        !self.bundle_refused.get()
    }

    /// Remembers that this kernel answered a bundled receive with EINVAL.
    pub(crate) fn refuse_bundle(&self) {
        self.bundle_refused.set(true);
    }

    /// Counts a multishot receive the kernel ended for want of a buffer.
    pub(crate) fn note_recv_buffers_exhausted(&self) {
        self.recv_buffers_exhausted
            .set(self.recv_buffers_exhausted.get() + 1);
    }

    /// Consumes what the socket ring has posted, for a stream that found
    /// its queue empty and would otherwise wait for a reactor pass. The
    /// queue is shared memory, so this costs no syscall when the kernel has
    /// already posted; when it has not, the ring is entered once between
    /// passes so deferred work runs, which is what keeps a reply already in
    /// the socket visible on the first poll. The preempt timer lives on the
    /// latency ring and is never touched here, so a reap asks for no pass.
    ///
    /// On a cooperative (`DEFER_TASKRUN`) ring, submitting queued SQEs already
    /// enters the kernel with `GETEVENTS` and runs deferred work, so
    /// `inline_enter_spent` is marked set when `submitted > 0` to avoid a
    /// redundant back-to-back `io_uring_enter` when no completions land yet.
    pub(crate) fn reap_socket_completions(&self) -> io::Result<usize> {
        let mut woke = 0;
        let Some(ring) = self.socket_ring() else {
            return Ok(0);
        };
        let Ok(mut ring) = ring.try_borrow_mut() else {
            return Ok(0);
        };
        let mut consumed = 0;
        if !ring.submission_queue().borrow().cancellations.is_empty() {
            if ring.cooperative {
                if !ring.try_coalesce_cancellations() {
                    consumed += Self::flush_post_consume_cancellations(&mut ring, &mut woke);
                }
            } else {
                ring.consume_cancellation_queue()
                    .or_else(Reactor::busy_ok)
                    .or_else(Reactor::again_ok)
                    .or_else(Reactor::intr_ok)?;
            }
        }
        let submitted = ring
            .consume_submission_queue()
            .or_else(Reactor::busy_ok)
            .or_else(Reactor::again_ok)
            .or_else(Reactor::intr_ok)?;
        if submitted > 0 && ring.cooperative && !ring.taskrun_flag {
            ring.inline_enter_spent = true;
        }
        ring.run_deferred_work_once()?;
        ring.flush_pending_taskrun()?;
        consumed += ring.consume_completion_queue(&mut woke);
        if consumed > 0 {
            ring.inline_enter_spent = false;
        }
        if !ring.submission_queue().borrow().cancellations.is_empty() {
            let reaped = Self::flush_post_consume_cancellations(&mut ring, &mut woke);
            if reaped > 0 {
                consumed += reaped;
                ring.inline_enter_spent = false;
            }
        }
        Ok(consumed)
    }

    /// Maximum `AsyncCancel` SQEs submitted in one `DEFER_TASKRUN` batch so
    /// each `io_uring_enter(GETEVENTS)` stays well below Linux's
    /// `io_run_local_work` completion cap (20/40 when `min_complete == 0`).
    const DEFER_CANCEL_CHUNK: usize = 16;

    /// Submits queued `AsyncCancel` SQEs on `ring` without invoking wakers
    /// (safe on `into_raw_fd()` / `into_accepted()` and `LocalExecutor::run`
    /// exit), chunking `DEFER_TASKRUN` batches below Linux's
    /// `io_run_local_work` cap, retrying `EINTR` (and reaping completions
    /// before retrying transient `EBUSY`/`EAGAIN`), draining residual local
    /// work, and reaping CQEs with deferred wakers once the CQ reaches half
    /// capacity so mass cancel flushes never overflow the CQ and terminate live
    /// multishot requests.
    ///
    /// Returns `true` when both the software cancellation deque and the ring's
    /// unsubmitted SQ are completely drained.
    fn flush_pending_cancellations_on_ring(ring: &mut SleepableRing) -> bool {
        let cq_cap = ring.ring.completion().capacity();
        let cq_watermark = (cq_cap / 2).max(2);
        let mut busy_retries = 0usize;
        loop {
            if ring.waiting_kernel_collection() >= cq_watermark || ring.has_cq_overflow() {
                ring.consume_completion_queue_defer_wakes();
            }
            let pushed = {
                let q = ring.submission_queue();
                let mut queue = q.borrow_mut();
                let mut pushed = 0usize;
                let limit = if ring.cooperative {
                    Self::DEFER_CANCEL_CHUNK
                } else {
                    usize::MAX
                };
                while pushed < limit {
                    match ring.submit_one_event(&mut queue.cancellations) {
                        Some(true) => pushed += 1,
                        Some(false) | None => break,
                    }
                }
                pushed
            };

            if ring.waiting_kernel_submission() == 0 {
                if pushed == 0 {
                    break;
                }
                continue;
            }

            if ring.waiting_kernel_collection() + pushed.saturating_mul(2) >= cq_watermark {
                ring.consume_completion_queue_defer_wakes();
            }

            let cq_before = ring.waiting_kernel_collection();
            let submitted = loop {
                match ring.submit_sqes() {
                    Ok(n) => break Ok(n),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => break Err(err),
                }
            };
            match submitted {
                Ok(0) => break,
                Ok(n) => {
                    busy_retries = 0;
                    ring.drain_cooperative_cancel_work(n, cq_before);
                    if ring.waiting_kernel_collection() >= cq_watermark || ring.has_cq_overflow() {
                        ring.consume_completion_queue_defer_wakes();
                    }
                }
                Err(err) if matches!(err.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN)) => {
                    let reaped = ring.consume_completion_queue_defer_wakes();
                    if reaped > 0 {
                        busy_retries = 0;
                        continue;
                    }
                    busy_retries += 1;
                    if busy_retries <= 4 {
                        continue;
                    }
                    break;
                }
                Err(_) => break,
            }
        }

        if !ring.cooperative {
            let _ = ring.flush_pending_taskrun();
        }
        !ring.submission_queue().borrow().has_cancellations()
            && ring.waiting_kernel_submission() == 0
    }

    /// Flushes cancellations queued on `ring`, submitting in
    /// `DEFER_TASKRUN`-safe chunks and reaping CQEs between chunks so mass
    /// drops neither hit the `io_run_local_work` cap nor overflow the CQ.
    fn flush_post_consume_cancellations(ring: &mut SleepableRing, woke: &mut usize) -> usize {
        let mut total_reaped = 0;
        let mut rounds = 0usize;
        loop {
            let has_cancels = !ring.submission_queue().borrow().cancellations.is_empty();
            if !has_cancels && ring.waiting_kernel_submission() == 0 {
                break;
            }
            let pushed = {
                let q = ring.submission_queue();
                let mut queue = q.borrow_mut();
                let mut pushed = 0usize;
                let limit = if ring.cooperative {
                    Self::DEFER_CANCEL_CHUNK
                } else {
                    ring.size.max(1)
                };
                while pushed < limit {
                    match ring.submit_one_event(&mut queue.cancellations) {
                        Some(true) => pushed += 1,
                        Some(false) | None => break,
                    }
                }
                pushed
            };

            if ring.waiting_kernel_submission() > 0 {
                let cq_before = ring.waiting_kernel_collection();
                let submitted = loop {
                    match ring.submit_sqes() {
                        Ok(n) => break Ok(n),
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => break Err(err),
                    }
                };
                let submitted = submitted
                    .or_else(Reactor::busy_ok)
                    .or_else(Reactor::again_ok)
                    .unwrap_or(0);
                if ring.cooperative && submitted > 0 {
                    ring.drain_cooperative_cancel_work(submitted, cq_before);
                } else if !ring.cooperative {
                    let _ = ring.flush_pending_taskrun();
                }
                let reaped = ring.consume_completion_queue(woke);
                total_reaped += reaped;
                if submitted == 0 && reaped == 0 {
                    break;
                }
            } else if pushed == 0 {
                break;
            }

            rounds += 1;
            if rounds > 1_000_000 {
                panic!("failed to flush cancellations on {} ring", ring.name());
            }
        }
        total_reaped
    }

    /// Flushes queued cancellations across both `main_ring` and `sock_ring`
    /// until neither makes further progress, so a late inline waker on
    /// `sock_ring` dropping a `main_ring` stream (or vice versa) cannot leave a
    /// cancellation stranded until the next reactor pass.
    fn flush_post_consume_cancellations_both(
        main_ring: &mut SleepableRing,
        sock_ring: &mut SleepableRing,
        woke: &mut usize,
    ) -> bool {
        let mut had_any = false;
        let mut rounds = 0usize;
        loop {
            let mut made_progress = false;
            let main_before = main_ring.submission_queue().borrow().cancellations.len();
            if main_before > 0 {
                had_any = true;
                let reaped = Self::flush_post_consume_cancellations(main_ring, woke);
                let main_after = main_ring.submission_queue().borrow().cancellations.len();
                made_progress |= reaped > 0 || main_after < main_before;
            }
            let sock_before = sock_ring.submission_queue().borrow().cancellations.len();
            if sock_before > 0 {
                had_any = true;
                let reaped = Self::flush_post_consume_cancellations(sock_ring, woke);
                let sock_after = sock_ring.submission_queue().borrow().cancellations.len();
                made_progress |= reaped > 0 || sock_after < sock_before;
            }
            if !made_progress {
                break;
            }
            rounds += 1;
            if rounds > 1_000_000 {
                panic!("failed to flush cross-ring cancellations");
            }
        }
        had_any
    }

    /// Submits queued cancellations for a transferred stream source on the
    /// exact ring that owns `queue` so the kernel drops its `struct file`
    /// reference before `into_raw_fd()` / `into_accepted()` hands the
    /// descriptor to another caller or executor, without side effects on
    /// unrelated rings.
    ///
    /// Returns `true` if the owning ring has neither queued software
    /// cancellations nor unsubmitted SQEs (costs zero syscalls when a prior
    /// reactor pass already submitted them), or `false` if the ring is
    /// currently borrowed by an active reactor pass or a submission could not
    /// complete.
    ///
    /// Never invokes wakers (avoiding reentrant waker execution). If the target
    /// ring is currently borrowed by an active reactor pass or
    /// `reap_socket_completions`, that caller flushes the queued cancellation
    /// before returning.
    pub(crate) fn flush_cancellations_for(&self, queue: &ReactorQueue) -> bool {
        let target = if Rc::ptr_eq(queue, &self.main_queue) {
            &self.main_ring
        } else if let Some(slot) = self.socket_ring.get() {
            if Rc::ptr_eq(queue, &slot.queue) {
                &slot.ring
            } else {
                return true;
            }
        } else {
            return true;
        };
        let Ok(mut ring) = target.try_borrow_mut() else {
            return false;
        };
        if !queue.borrow().has_cancellations() && ring.waiting_kernel_submission() == 0 {
            return true;
        }
        Self::flush_pending_cancellations_on_ring(&mut ring)
    }

    /// Submits any queued cancellations on `main_ring` and `socket_ring` and
    /// reaps the resulting CQEs with deferred wakers when
    /// [`LocalExecutor::run`](crate::LocalExecutor::run) exits or unwinds.
    ///
    /// Because stream drops batch `AsyncCancel` submissions lazily onto the
    /// next reactor pass, a stream dropped just before `LocalExecutor::run`
    /// returns would otherwise keep its kernel `struct file` reference pinned
    /// until the next `run()` call or `drop(executor)`, stalling a peer waiting
    /// for EOF / TCP FIN while the executor stays alive. Costs zero syscalls
    /// when no cancellations are pending.
    pub(crate) fn flush_all_cancellations(&self) {
        if let Ok(mut main_ring) = self.main_ring.try_borrow_mut() {
            if main_ring.submission_queue.borrow().has_cancellations()
                || main_ring.waiting_kernel_submission() > 0
            {
                Self::flush_pending_cancellations_on_ring(&mut main_ring);
                main_ring.consume_completion_queue_defer_wakes();
            }
        }
        if let Some(slot) = self.socket_ring.get() {
            if let Ok(mut sock_ring) = slot.ring.try_borrow_mut() {
                if sock_ring.submission_queue.borrow().has_cancellations()
                    || sock_ring.waiting_kernel_submission() > 0
                {
                    Self::flush_pending_cancellations_on_ring(&mut sock_ring);
                    sock_ring.consume_completion_queue_defer_wakes();
                }
            }
        }
    }

    /// Whether the socket ring is currently borrowed (for example while a
    /// completion waker polls a stream inline during a reactor pass).
    pub(crate) fn socket_ring_busy(&self) -> bool {
        self.socket_ring()
            .is_some_and(|ring| ring.try_borrow_mut().is_err())
    }

    /// Whether there is a socket ring and it defers its task work.
    #[cfg(test)]
    pub(crate) fn socket_ring_is_cooperative(&self) -> bool {
        self.socket_ring()
            .is_some_and(|ring| ring.borrow().cooperative)
    }

    /// Total `io_uring_enter` calls made on the main ring so far.
    #[cfg(test)]
    pub(crate) fn main_ring_enter_count(&self) -> u64 {
        self.main_ring.borrow().enter_count
    }

    /// Whether a latency-timer timeout is currently armed on the latency ring.
    #[cfg(test)]
    pub(crate) fn has_armed_latency_timer(&self) -> bool {
        self.latency_timer_armed_for.get().is_some()
    }

    /// The deadline for which a latency-timer timeout is currently armed on the
    /// latency ring, if any.
    #[cfg(test)]
    pub(crate) fn armed_latency_timer_deadline(&self) -> Option<Instant> {
        self.latency_timer_armed_for.get()
    }

    pub(crate) fn install_eventfd(&self) {
        if !self.eventfd_src.is_installed().unwrap() {
            if let Ok(mut lat_ring) = self.latency_ring.try_borrow_mut() {
                lat_ring.install_eventfd(&self.eventfd_src);
            }
        }
    }

    pub(crate) fn process_foreign_wakes(&self) -> usize {
        self.notifier.process_foreign_wakes()
    }

    pub(crate) fn alloc_dma_buffer(&self, size: usize) -> DmaBuffer {
        let mut poll_ring = self.poll_ring.borrow_mut();
        poll_ring.alloc_dma_buffer(size)
    }

    /// Writes with the fixed-buffer opcode only a buffer from this reactor's
    /// own pool. One from an executor that ran earlier on the thread carries
    /// an index into that reactor's registration, which these rings do not
    /// have, so it is written as plain memory.
    pub(crate) fn write_dma(&self, source: &Source, pos: u64) {
        let op = match &*source.source_type() {
            SourceType::Write(
                PollableStatus::NonPollable(DirectIo::Disabled),
                IoBuffer::DmaSource(buf),
            ) => UringOpDescriptor::Write(buf.as_ptr(), buf.len(), pos),
            SourceType::Write(_, IoBuffer::DmaSource(buf)) => {
                match buf.registered_index_in(&self.poll_ring.borrow().allocator) {
                    Some(id) => UringOpDescriptor::WriteFixed(buf.as_ptr(), buf.len(), pos, id),
                    None => UringOpDescriptor::Write(buf.as_ptr(), buf.len(), pos),
                }
            }
            x => panic!("Unexpected source type for write: {:?}", x),
        };
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn write_buffered(&self, source: &Source, pos: u64) {
        let op = match &*source.source_type() {
            SourceType::Write(
                PollableStatus::NonPollable(DirectIo::Disabled),
                IoBuffer::Buffered(buf),
            ) => UringOpDescriptor::Write(buf.as_ptr(), buf.len(), pos),
            x => panic!("Unexpected source type for write: {:?}", x),
        };
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn read_dma(&self, source: &Source, pos: u64, size: usize) {
        let op = UringOpDescriptor::ReadFixed(pos, size);
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn read_buffered(&self, source: &Source, pos: u64, size: usize) {
        let op = UringOpDescriptor::Read(pos, size);
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn poll_ready(&self, source: &Source, flags: PollFlags) {
        let op = UringOpDescriptor::PollAdd(flags);
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn supports_poll_multi(&self) -> bool {
        supports_poll_multi()
    }

    pub(crate) fn poll_ready_multi(&self, source: &Source, flags: u32) {
        let op = UringOpDescriptor::PollAddMulti(flags);
        let queue = self
            .ensure_socket_ring_queue()
            .unwrap_or_else(|| Rc::clone(&self.main_queue));
        queue_request_into_queue(queue, source, op, &mut self.source_map.borrow_mut());
    }

    pub(crate) fn send(&self, source: &Source, flags: MsgFlags) {
        let op = match &*source.source_type() {
            SourceType::SockSend(buf) => {
                UringOpDescriptor::SockSend(buf.as_ptr(), buf.len(), flags.bits())
            }
            _ => unreachable!(),
        };
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn sendmsg(&self, source: &Source, flags: MsgFlags) {
        assert!(
            matches!(&*source.source_type(), SourceType::SockSendMsg(_)),
            "Unexpected source type for sendmsg: {:?}",
            *source.source_type()
        );
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::SockSendMsg(flags.bits()),
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn recv_into(&self, source: &Source, flags: MsgFlags) {
        let op = UringOpDescriptor::SockRecvInto(flags.bits());
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    /// Arms a multishot receive: one request that completes once per
    /// arrival into a buffer from the executor's ring.
    ///
    /// Enqueues directly through [`SocketRingSlot::queue`] without borrowing
    /// `RefCell<SleepableRing>`, so inline completion wakers calling
    /// `buffered_with()` never panic on reentrant ring borrows.
    pub(crate) fn recv_multi(&self, source: &Source, bundle: bool) {
        let queue = self
            .socket_ring
            .get()
            .map(|slot| Rc::clone(&slot.queue))
            .expect("a multishot receive is armed only through the socket ring's buffers");
        queue_request_into_queue(
            queue,
            source,
            UringOpDescriptor::RecvMulti(bundle),
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn recv(&self, source: &Source, len: usize, flags: MsgFlags) {
        let op = UringOpDescriptor::SockRecv(len, flags.bits());
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn recvmsg(&self, source: &Source, len: usize, flags: MsgFlags) {
        let op = UringOpDescriptor::SockRecvMsg(len, flags.bits());
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn connect(&self, source: &Source) {
        assert!(
            matches!(&*source.source_type(), SourceType::Connect(_, _)),
            "Unexpected source type for connect: {:?}",
            *source.source_type()
        );
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::Connect,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn accept(&self, source: &Source) {
        assert!(
            matches!(&*source.source_type(), SourceType::Accept),
            "Unexpected source type for accept: {:?}",
            *source.source_type()
        );
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::Accept,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn fdatasync(&self, source: &Source) {
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::FDataSync,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn fallocate(&self, source: &Source, offset: u64, size: u64, flags: libc::c_int) {
        let op = UringOpDescriptor::Fallocate(offset, size, flags);
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    fn enqueue_blocking_request(
        &self,
        source: Pin<Rc<RefCell<InnerSource>>>,
        op: BlockingThreadOp,
    ) -> impl Future<Output = ()> {
        self.blocking_thread.push(op, source)
    }

    /// Truncates on the ring where the kernel has `FTRUNCATE`.
    ///
    /// That opcode arrived in 6.9, so the blocking path is the one most
    /// kernels in service still take.
    pub(crate) fn truncate(&self, source: &Source, size: u64) -> impl Future<Output = ()> {
        let blocking = if supports_optional_op(opcode::Ftruncate::CODE) {
            queue_request_into_ring(
                &mut *self.ring_for_source(source),
                source,
                UringOpDescriptor::Truncate(size),
                &mut self.source_map.borrow_mut(),
            );
            None
        } else {
            match pool_descriptor(source.raw()) {
                Ok(fd) => Some(self.enqueue_blocking_request(
                    source.inner.clone(),
                    BlockingThreadOp::Truncate(fd, size as _),
                )),
                Err(err) => {
                    source.inner.borrow_mut().wakers.result = Some(Err(err));
                    None
                }
            }
        };

        async move {
            if let Some(waiter) = blocking {
                waiter.await;
            }
        }
    }

    /// Renames on the ring where the kernel has `RENAMEAT`, and on the
    /// blocking pool where it does not.
    ///
    /// The source owns both paths for as long as the operation is in flight,
    /// which is what makes handing their pointers to the kernel sound.
    pub(crate) fn rename(&self, source: &Source) -> impl Future<Output = ()> {
        let blocking = if supports_optional_op(opcode::RenameAt::CODE) {
            let (old_path, new_path) = match &*source.source_type() {
                SourceType::Rename(o, n) => (o.as_ptr(), n.as_ptr()),
                _ => panic!("Unexpected source for rename operation"),
            };
            let op = UringOpDescriptor::Rename(old_path as _, new_path as _);
            queue_request_into_ring(
                &mut *self.ring_for_source(source),
                source,
                op,
                &mut self.source_map.borrow_mut(),
            );
            None
        } else {
            let (old_path, new_path) = match &*source.source_type() {
                SourceType::Rename(o, n) => (o.clone(), n.clone()),
                _ => panic!("Unexpected source for rename operation"),
            };
            Some(self.enqueue_blocking_request(
                source.inner.clone(),
                BlockingThreadOp::Rename(old_path, new_path),
            ))
        };

        async move {
            if let Some(waiter) = blocking {
                waiter.await;
            }
        }
    }

    pub(crate) fn copy_file_range(&self, source: &Source, pos: u64) -> impl Future<Output = ()> {
        let (fd_in, off_in, len) = match &*source.source_type() {
            SourceType::CopyFileRange(fd_in, off_in, len) => (*fd_in, *off_in, *len),
            _ => panic!("Unexpected source for copy_file_range operation"),
        };

        let offset =
            |off: u64| i64::try_from(off).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
        let op = pool_descriptor(fd_in).and_then(|fd_in| {
            Ok(BlockingThreadOp::CopyFileRange(
                fd_in,
                offset(off_in)?,
                pool_descriptor(source.raw())?,
                offset(pos)?,
                len,
            ))
        });
        let blocking = match op {
            Ok(op) => Some(self.enqueue_blocking_request(source.inner.clone(), op)),
            Err(err) => {
                source.inner.borrow_mut().wakers.result = Some(Err(err));
                None
            }
        };

        async move {
            if let Some(waiter) = blocking {
                waiter.await;
            }
        }
    }

    /// Creates a directory on the ring where the kernel has `MKDIRAT`.
    pub(crate) fn create_dir(
        &self,
        source: &Source,
        mode: libc::c_int,
    ) -> impl Future<Output = ()> {
        let blocking = if supports_optional_op(opcode::MkDirAt::CODE) {
            let path = match &*source.source_type() {
                SourceType::CreateDir(p) => p.as_ptr(),
                _ => panic!("Unexpected source for create_dir operation"),
            };
            let op = UringOpDescriptor::CreateDir(path as _, mode as u32);
            queue_request_into_ring(
                &mut *self.ring_for_source(source),
                source,
                op,
                &mut self.source_map.borrow_mut(),
            );
            None
        } else {
            let path = match &*source.source_type() {
                SourceType::CreateDir(p) => p.clone(),
                _ => panic!("Unexpected source for create_dir operation"),
            };
            Some(self.enqueue_blocking_request(
                source.inner.clone(),
                BlockingThreadOp::CreateDir(path, mode),
            ))
        };

        async move {
            if let Some(waiter) = blocking {
                waiter.await;
            }
        }
    }

    /// Unlinks on the ring where the kernel has `UNLINKAT`.
    pub(crate) fn remove_file(&self, source: &Source) -> impl Future<Output = ()> {
        let blocking = if supports_optional_op(opcode::UnlinkAt::CODE) {
            let path = match &*source.source_type() {
                SourceType::Remove(p) => p.as_ptr(),
                _ => panic!("Unexpected source for remove operation"),
            };
            let op = UringOpDescriptor::Remove(path as _);
            queue_request_into_ring(
                &mut *self.ring_for_source(source),
                source,
                op,
                &mut self.source_map.borrow_mut(),
            );
            None
        } else {
            let path = match &*source.source_type() {
                SourceType::Remove(p) => p.clone(),
                _ => panic!("Unexpected source for remove operation"),
            };
            Some(
                self.enqueue_blocking_request(source.inner.clone(), BlockingThreadOp::Remove(path)),
            )
        };

        async move {
            if let Some(waiter) = blocking {
                waiter.await;
            }
        }
    }

    pub(crate) fn run_blocking(
        &self,
        source: &Source,
        f: Box<dyn FnOnce() + Send + 'static>,
    ) -> impl Future<Output = ()> {
        assert!(matches!(&*source.source_type(), SourceType::BlockingFn));

        let op = BlockingThreadOp::Fn(f);
        self.enqueue_blocking_request(source.inner.clone(), op)
    }

    pub(crate) fn close(&self, source: &Source) {
        let op = UringOpDescriptor::Close;
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn statx_fd(&self, source: &Source) {
        assert!(
            matches!(&*source.source_type(), SourceType::Statx(_)),
            "Unexpected source for statx operation: {:?}",
            *source.source_type()
        );
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::StatxFd,
            &mut self.source_map.borrow_mut(),
        );
    }

    pub(crate) fn open_at(&self, source: &Source, flags: libc::c_int, mode: libc::mode_t) {
        let pathptr = match &*source.source_type() {
            SourceType::Open(path) => path.as_ptr(),
            _ => panic!("Wrong source type!"),
        };
        let op = UringOpDescriptor::Open(pathptr as _, flags, mode as _);
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            op,
            &mut self.source_map.borrow_mut(),
        );
    }

    #[cfg(any(test, feature = "bench"))]
    pub(crate) fn nop(&self, source: &Source) {
        queue_request_into_ring(
            &mut *self.ring_for_source(source),
            source,
            UringOpDescriptor::Nop,
            &mut self.source_map.borrow_mut(),
        );
    }

    /// io_uring can return `EBUSY` when submitting more requests would
    /// over-commit the system. This is fine: we just need to make sure that we
    /// don't sleep and that we don't failed rushed polls. So we just ignore
    /// this error
    fn busy_ok<T: Default>(x: std::io::Error) -> io::Result<T> {
        match x.raw_os_error() {
            Some(libc::EBUSY) => Ok(Default::default()),
            Some(_) => Err(x),
            None => Err(x),
        }
    }

    /// io_uring can return `EAGAIN` when the CQE queue is full, and we try to
    /// push more requests. This is fine: we just need to make sure that we
    /// don't sleep and that we don't failed rushed polls. So we just ignore
    /// this error
    fn again_ok<T: Default>(x: std::io::Error) -> io::Result<T> {
        match x.raw_os_error() {
            Some(libc::EAGAIN) => Ok(Default::default()),
            Some(_) => Err(x),
            None => Err(x),
        }
    }

    /// io_uring can return `EINTR` if the syscall was interrupted by a signal
    /// delivery. This is fine: we just need to make sure that we
    /// don't sleep and that we don't failed rushed polls. So we just ignore
    /// this error
    fn intr_ok<T: Default>(x: std::io::Error) -> io::Result<T> {
        match x.raw_os_error() {
            Some(libc::EINTR) => Ok(Default::default()),
            Some(_) => Err(x),
            None => Err(x),
        }
    }

    /// We want to go to sleep, but we can only go to sleep in one of the rings,
    /// as we only have one thread. There are more than one sleepable rings, so
    /// what we do is we take advantage of the fact that the ring's `ring_fd` is
    /// pollable and register a `POLL_ADD` event into the ring we will wait on.
    ///
    /// We may not be able to register an `SQE` at this point, so we return an
    /// Error and will just not sleep.
    fn link_rings_and_sleep(&self, ring: &mut SleepableRing, fds: &[RawFd]) -> io::Result<()> {
        let mut links: SmallVec<[Source; 2]> = SmallVec::with_capacity(fds.len());
        for &fd in fds {
            links.push(Source::new(
                IoRequirements::default(),
                fd,
                SourceType::LinkRings,
                None,
                None,
            ));
        }
        ring.sleep(&links).or_else(Self::busy_ok).map(|_| {})
    }

    pub(crate) fn poll_io(&self, woke: &mut usize) -> io::Result<()> {
        self.poll_ring.borrow_mut().poll(woke)?;
        {
            let mut main_ring = self.main_ring.borrow_mut();
            main_ring.poll(woke)?;
            if !main_ring
                .submission_queue()
                .borrow()
                .cancellations
                .is_empty()
            {
                Self::flush_post_consume_cancellations(&mut main_ring, woke);
            }
        }
        self.latency_ring.borrow_mut().poll(woke)?;
        if let Some(socket_ring) = self.socket_ring() {
            let mut socket_ring = socket_ring.borrow_mut();
            if !socket_ring.is_idle() {
                if socket_ring.recheck_deferred_throttles() {
                    flush_cancellations!(into woke; socket_ring);
                    flush_rings!(socket_ring)?;
                }
                socket_ring.run_deferred_work_for_pass(false)?;
                socket_ring.poll(woke)?;
                if !socket_ring
                    .submission_queue()
                    .borrow()
                    .cancellations
                    .is_empty()
                {
                    Self::flush_post_consume_cancellations(&mut socket_ring, woke);
                }
            }
        }
        *woke += self.flush_syscall_thread();
        Ok(())
    }

    pub(crate) fn rush_dispatch(&self, src: &Source, woke: &mut usize) -> io::Result<()> {
        let ring = &mut *self.ring_for_source(src);
        if ring.may_rush() {
            ring.poll(woke)
        } else {
            Ok(())
        }
    }

    /// This function can be passed two timers. Because they play different
    /// roles we keep them separate instead of overloading the same
    /// parameter.
    ///
    /// * The first is the preempt timer. It is designed to take the current
    ///   task queue out of the cpu. If nothing else fires in the latency ring
    ///   the preempt timer will, making need_preempt return true. Currently, we
    ///   always install a preempt timer in the upper layers but from the point
    ///   of view of the io_uring implementation it is optional: it is perfectly
    ///   valid not to have one. Preempt timers are installed by Glommio
    ///   executor runtime.
    ///
    /// * The second is the user timer. It is installed per a user request when
    ///   the user creates a `Timer` (or `TimerAction`).
    ///
    /// A third, the latency timer, is the deadline of the earliest user timer
    /// registered from a `Latency::Matters` queue. Unlike the user timer it is
    /// armed while tasks run, so that it can preempt them, see
    /// [`Self::refresh_latency_timer`].
    ///
    /// At some level, those are both just timers and can be coalesced. And they
    /// certainly are: if there is a user timer that needs to fire in 1ms, and
    /// we want the preempt_timer to also fire around 1ms, there is no need
    /// to register two timers. At the end of the day, all that matters is
    /// that the latency ring flares and that we leave the CPU. That is
    /// because unlike I/O, we don't have one Source per timer, and
    /// parking.rs just keeps them on a wheel and just tell us about what is
    /// the next expiration.
    ///
    /// However, they are also different. The main source of difference is sleep
    /// and wake behavior:
    ///
    /// * When there is no more work to do, and we go to sleep, we do not want
    ///   to register the preempt timer: it is designed to fire periodically to
    ///   take us out of the CPU and if there is no task queue running, we don't
    ///   want to wake up and spend power just for that. However, if there is a
    ///   user timer that needs to fire in the future we must register it.
    ///   Otherwise, we will sleep and never wake up.
    ///
    /// * The user timer point of expiration never changes. So once we register
    ///   it we don't need to rearm it until it fires. The preempt timer wants
    ///   rearming as close as possible to the point where we *leave* this
    ///   method, so that a task queue gets a full slice: if we spin here for
    ///   3ms and the preempt timer is 10ms that would leave the next task
    ///   queue just 7ms to run.
    ///
    ///   Rearming it on *every* call costs more than that is worth. A queue
    ///   doing continuous I/O returns here every few microseconds against a
    ///   deadline measured in milliseconds, so the timer is cancelled before
    ///   it can ever fire: over 600ms of ping-pong it was installed 38,526
    ///   times and fired none. The slice discipline the rearm protects does
    ///   not exist on that path, because preemption never happens at all.
    ///
    ///   So an armed timer that has not fired and was asked for the same
    ///   duration is left alone, and a queue gets what remains of the current
    ///   interval rather than a fresh one. Measured, that costs nothing: two
    ///   equally weighted I/O queues split the cpu 1.000 either way, and the
    ///   longest either waits for a turn falls from 179us to 82us.
    ///
    /// The steps, in order:
    ///
    /// * Consume all events from the rings.
    /// * Decide whether the armed preempt timer can be kept. It can when it
    ///   has not fired and was asked for the same duration; otherwise it is
    ///   dropped here. A timer is always dropped before sleeping, further
    ///   down, since one left armed would wake us.
    /// * Schedule the throughput-based timeout when `main_ring` has at least
    ///   `ring_depth` non-throughput operations in flight or queued, dropping
    ///   any stale one from the previous pass so completion counts never carry
    ///   across passes. When fewer than `ring_depth` operations are pending,
    ///   `Timeout(count = ring_depth)` is unreachable and elided completely.
    /// * Flush cancellations. This will only dispatch if we run out of sqes.
    ///   Which means until `flush_rings!` nothing is really send to the
    ///   kernel... which happens right here. If you ever reorder this code
    ///   just be careful about this dependency.
    /// * Pick up the results of any cancellations.
    /// * If we generated any event so far, we can't sleep. Need to handle
    ///   them.
    ///
    /// When sleeping:
    ///
    /// * It's ok to sleep, but if there is a timer set, we need to make sure
    ///   we wake up to handle it. The user timer is queried lazily here so
    ///   non-sleeping passes never scan the plain timer wheel. If the kernel
    ///   does not take that timer (`flush_rings!` lets `EBUSY`, `EAGAIN` and
    ///   `EINTR` through as no submissions), we don't sleep this time.
    /// * From this moment on the remote executors are aware that we are
    ///   sleeping. We have to sweep the remote channels function once more
    ///   because since last time until now it could be that something
    ///   happened in a remote executor that opened up room. If it did we
    ///   bail on sleep and go process it.
    ///   This final remote-event check can also destroy abandoned tasks.
    ///   Ring borrows are released around the callback so their destructors
    ///   can submit I/O, then reacquired before further ring operations.
    /// * Symmetric `SeqCst` atomic fences pair [`SleepNotifier::sleep_unless_woken`]
    ///   with [`SleepNotifier::notify`] and unconnected shared-channel drops so
    ///   either the drain sees the published work or the notifier observes
    ///   `should_notify == true`, without issuing process-wide `sys_membarrier`
    ///   IPIs.
    /// * May have new cancellations related to the link ring fd; flush them.
    /// * Woke up, so no need to notify us anymore.
    ///
    /// # A note about `need_preempt`
    ///
    /// If in the last call to `consume_rings!` some events completed, the
    /// tail and head would have moved to match. So it does not matter that
    /// events were generated after we registered the timer: since we
    /// consumed them here, `need_preempt()` should be false at this point.
    /// As soon as the next event in the preempt ring completes, though, then
    /// it will be true.
    #[cfg(test)]
    pub(crate) fn wait<Preempt, F>(
        &self,
        preempt_timer: Preempt,
        user_timer: Option<Duration>,
        latency_timer: Option<(Instant, Duration)>,
        may_sleep: bool,
        woke: usize,
        process_remote_channels: F,
    ) -> io::Result<bool>
    where
        Preempt: Fn() -> Option<Duration>,
        F: Fn() -> usize,
    {
        self.wait_with_recheck(
            preempt_timer,
            || user_timer,
            latency_timer,
            may_sleep,
            true,
            woke,
            process_remote_channels,
        )
    }

    /// Like [`Self::wait`], allowing callers to defer
    /// [`SleepableRing::recheck_deferred_throttles`] when no task queue has
    /// run since the previous reactor pass (for example the non-sleeping pass
    /// immediately following an idle wakeup in `LocalExecutor::run`) and to
    /// compute `user_timer` lazily only when committing to sleep.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn wait_with_recheck<Preempt, UserTimer, F>(
        &self,
        preempt_timer: Preempt,
        user_timer: UserTimer,
        latency_timer: Option<(Instant, Duration)>,
        may_sleep: bool,
        recheck_throttles: bool,
        woke: usize,
        process_remote_channels: F,
    ) -> io::Result<bool>
    where
        Preempt: Fn() -> Option<Duration>,
        UserTimer: FnOnce() -> Option<Duration>,
        F: Fn() -> usize,
    {
        self.wait_with_after_drain(
            preempt_timer,
            user_timer,
            latency_timer,
            may_sleep,
            recheck_throttles,
            woke,
            process_remote_channels,
            |_| {},
        )
    }

    /// [`Self::wait`], with `after_drain` run once the rings are drained.
    ///
    /// A rearm at the end can replace a timer that has not fired, so its
    /// cancellation is flushed with the new timer rather than left for the
    /// next pass.
    #[allow(clippy::too_many_arguments)]
    fn wait_with_after_drain<Preempt, UserTimer, F, AfterDrain>(
        &self,
        preempt_timer: Preempt,
        user_timer: UserTimer,
        latency_timer: Option<(Instant, Duration)>,
        may_sleep: bool,
        recheck_throttles: bool,
        mut woke: usize,
        process_remote_channels: F,
        after_drain: AfterDrain,
    ) -> io::Result<bool>
    where
        Preempt: Fn() -> Option<Duration>,
        UserTimer: FnOnce() -> Option<Duration>,
        F: Fn() -> usize,
        AfterDrain: FnOnce(&Self),
    {
        woke += self.flush_syscall_thread();

        let mut poll_ring = self.poll_ring.borrow_mut();
        let mut main_ring = self.main_ring.borrow_mut();
        let mut lat_ring = self.latency_ring.borrow_mut();
        let mut sock_ring = self.socket_ring().map(|ring| ring.borrow_mut());

        if let Some(sock_ring) = sock_ring.as_deref_mut() {
            if !sock_ring.is_idle() {
                if recheck_throttles && sock_ring.recheck_deferred_throttles() {
                    flush_cancellations!(into &mut woke; sock_ring);
                    flush_rings!(sock_ring)?;
                    consume_rings!(into &mut woke; sock_ring);
                }
                if !may_sleep {
                    let slice_expired = sock_ring.inline_enter_spent
                        && (lat_ring.waiting_kernel_collection() > 0
                            || self.lazy_preempt_is_expired());
                    sock_ring.run_deferred_work_for_pass(slice_expired)?;
                    sock_ring.flush_pending_taskrun()?;
                    consume_rings!(into &mut woke; sock_ring);
                } else {
                    sock_ring.flush_pending_taskrun()?;
                    consume_rings!(into &mut woke; sock_ring);
                }
            }
        }
        main_ring.flush_pending_taskrun()?;
        consume_rings!(into &mut woke; lat_ring, poll_ring, main_ring);

        let preempt = preempt_timer();
        self.discard_unusable_preempt_timer(preempt, may_sleep);
        self.refresh_latency_timer(&mut lat_ring, latency_timer, preempt);

        let (prev_throughput_in_kernel, prev_throughput_enqueued) =
            match self.throughput_preemption_timeout_src.take() {
                Some(src) => {
                    let counts = match src.inner.borrow().enqueued.as_ref().map(|e| e.status) {
                        Some(EnqueuedStatus::Dispatched) => (2usize, 0usize),
                        Some(EnqueuedStatus::Enqueued) => (0usize, 2usize),
                        _ => (0usize, 0usize),
                    };
                    drop(src);
                    counts
                }
                None => (0, 0),
            };
        let non_throughput_in_flight = (main_ring.in_kernel()
            + main_ring.waiting_kernel_submission())
        .saturating_sub(prev_throughput_in_kernel + main_ring.persistent_in_kernel);
        let submissions_len = main_ring.submission_queue().borrow().submissions.len();
        let should_arm_throughput = if non_throughput_in_flight
            + submissions_len.saturating_sub(prev_throughput_enqueued)
            < self.ring_depth()
        {
            false
        } else if non_throughput_in_flight >= self.ring_depth() {
            true
        } else {
            let queue = main_ring.submission_queue();
            let submissions = &queue.borrow().submissions;
            let source_map = self.source_map.borrow();
            non_throughput_in_flight + count_live_submissions(submissions, &source_map)
                >= self.ring_depth()
        };
        let mut armed_throughput = false;
        if should_arm_throughput {
            if !self.eventfd_src.is_installed().unwrap() {
                if lat_ring.ring.submission().is_full() {
                    flush_cancellations!(into &mut woke; lat_ring);
                    flush_rings!(lat_ring)?;
                }
                lat_ring.install_eventfd(&self.eventfd_src);
            } else if lat_ring.eventfd_pending_sqes > 0 {
                flush_cancellations!(into &mut woke; lat_ring);
                flush_rings!(lat_ring)?;
            }
            if lat_ring.is_eventfd_submitted(&self.eventfd_src) {
                self.throughput_preemption_timeout_src.set(Some(
                    main_ring.prepare_throughput_preemption_timer(
                        self.ring_depth() as u32,
                        self.eventfd_src.raw(),
                    ),
                ));
                armed_throughput = true;
            }
        }

        flush_cancellations!(into &mut woke; lat_ring, poll_ring, main_ring);
        flush_rings!(lat_ring, poll_ring, main_ring)?;
        consume_rings!(into &mut woke; lat_ring, poll_ring, main_ring);
        if armed_throughput && !self.eventfd_src.is_installed().unwrap() {
            lat_ring.install_eventfd(&self.eventfd_src);
        }
        if !main_ring
            .submission_queue()
            .borrow()
            .cancellations
            .is_empty()
        {
            Self::flush_post_consume_cancellations(&mut main_ring, &mut woke);
        }
        if sock_ring.is_none() {
            sock_ring = self.socket_ring().map(|ring| ring.borrow_mut());
        }
        if let Some(sock_ring) = sock_ring.as_deref_mut() {
            if !sock_ring.is_idle() {
                flush_cancellations!(into &mut woke; sock_ring);
                flush_rings!(sock_ring)?;
                sock_ring.flush_pending_taskrun()?;
                consume_rings!(into &mut woke; sock_ring);
                Self::flush_post_consume_cancellations_both(&mut main_ring, sock_ring, &mut woke);
            }
        }
        let mut should_sleep = may_sleep
            && (woke == 0)
            && poll_ring.can_sleep()
            && main_ring.can_sleep()
            && lat_ring.can_sleep()
            && sock_ring.as_deref_mut().is_none_or(|ring| ring.can_sleep());

        if should_sleep {
            if let Some(sock_ring) = sock_ring.as_deref_mut() {
                if !sock_ring.is_idle() {
                    sock_ring.inline_enter_spent = false;
                    sock_ring.run_deferred_work()?;
                    sock_ring.flush_pending_taskrun()?;
                    consume_rings!(into &mut woke; sock_ring);
                    let had_cancellations = Self::flush_post_consume_cancellations_both(
                        &mut main_ring,
                        sock_ring,
                        &mut woke,
                    );
                    should_sleep = woke == 0
                        && !had_cancellations
                        && main_ring.can_sleep()
                        && sock_ring.can_sleep();
                }
            }
        }

        let main_busy = main_ring.in_kernel() > 0 || main_ring.waiting_kernel_submission() > 0;
        let sock_busy = sock_ring.as_deref_mut().is_some_and(|ring| {
            ring.in_kernel() > 0 || ring.waiting_kernel_submission() > 0 || ring.needs_getevents()
        });
        let direct_lat_sleep = !main_busy && !sock_busy;

        if should_sleep && !self.eventfd_src.is_installed().unwrap() {
            if direct_lat_sleep {
                lat_ring.install_eventfd_inner(&self.eventfd_src, false);
                should_sleep = self.eventfd_src.is_installed().unwrap();
            } else {
                lat_ring.install_eventfd(&self.eventfd_src);
                should_sleep = self.eventfd_src.is_installed().unwrap() && lat_ring.can_sleep();
            }
        }

        after_drain(self);
        let settled = Settled(());

        let settled = if should_sleep {
            drop(settled);
            drop(self.latency_preemption_timeout_src.take());
            self.latency_preemption_armed_for.set(None);
            self.latency_preemption_fires_by.set(None);
            self.lazy_preempt_deadline.set(None);
            self.lazy_preempt_checks.set(0);
            self.lazy_preempt_expired.set(false);

            if let Some(dur) = user_timer() {
                self.latency_preemption_timeout_src
                    .set(Some(lat_ring.prepare_latency_preemption_timer(dur)));
                if direct_lat_sleep {
                    let q = lat_ring.submission_queue();
                    let mut queue = q.borrow_mut();
                    lat_ring
                        .consume_sqe_queue(&mut queue.submissions, false)
                        .or_else(Self::busy_ok)
                        .or_else(Self::again_ok)
                        .or_else(Self::intr_ok)?;
                    should_sleep = queue.submissions.is_empty();
                } else {
                    should_sleep = flush_rings!(lat_ring)? > 0;
                }
            }
            if should_sleep {
                debug_assert!(self.eventfd_src.is_installed().unwrap());
                drop((poll_ring, main_ring, lat_ring, sock_ring));
                let mut direct_sleep_ok = true;
                let _ = self.notifier.sleep_unless_woken(
                    || process_remote_channels() + self.flush_syscall_thread(),
                    || {
                        let mut poll_ring = self.poll_ring.borrow_mut();
                        let mut main_ring = self.main_ring.borrow_mut();
                        let mut lat_ring = self.latency_ring.borrow_mut();
                        let mut sock_ring = self.socket_ring().map(|ring| ring.borrow_mut());
                        let has_unsubmitted_work =
                            !poll_ring.submission_queue().borrow().is_empty()
                                || !main_ring.submission_queue().borrow().is_empty()
                                || main_ring.waiting_kernel_submission() > 0
                                || main_ring.needs_getevents()
                                || !main_ring.deferred_wakes.is_empty()
                                || !lat_ring.submission_queue().borrow().is_empty()
                                || lat_ring.needs_getevents()
                                || !lat_ring.deferred_wakes.is_empty()
                                || sock_ring.as_deref_mut().is_some_and(|ring| {
                                    !ring.submission_queue().borrow().is_empty()
                                        || ring.waiting_kernel_submission() > 0
                                        || ring.needs_getevents()
                                        || !ring.deferred_wakes.is_empty()
                                });
                        if self.eventfd_src.is_installed().unwrap() {
                            let mut used_direct_sleep = false;
                            if !has_unsubmitted_work {
                                let main_busy = main_ring.in_kernel() > 0
                                    || main_ring.waiting_kernel_submission() > 0;
                                let sock_busy =
                                    sock_ring.as_deref_mut().is_some_and(|ring| !ring.is_idle());
                                let needs_link_sleep = main_busy || sock_busy;
                                let can_link_sleep = if needs_link_sleep
                                    && lat_ring.waiting_kernel_submission() > 0
                                {
                                    flush_rings!(lat_ring)?;
                                    if lat_ring.waiting_kernel_submission() > 0
                                        || !lat_ring.can_sleep()
                                    {
                                        direct_sleep_ok = false;
                                        false
                                    } else {
                                        true
                                    }
                                } else {
                                    true
                                };
                                if can_link_sleep {
                                    match (sock_ring.as_deref_mut(), main_busy, sock_busy) {
                                        (Some(sock_ring), true, true) => self
                                            .link_rings_and_sleep(sock_ring, &self.link_fds)
                                            .expect("some error"),
                                        (Some(sock_ring), false, true) => self
                                            .link_rings_and_sleep(sock_ring, &self.link_fds[1..])
                                            .expect("some error"),
                                        (_, true, false) => self
                                            .link_rings_and_sleep(
                                                &mut main_ring,
                                                &self.link_fds[1..],
                                            )
                                            .expect("some error"),
                                        _ => {
                                            used_direct_sleep = true;
                                            direct_sleep_ok = lat_ring.sleep_direct()?;
                                        }
                                    }
                                }
                            }
                            if used_direct_sleep {
                                consume_rings!(into &mut 0; lat_ring);
                                if !main_ring
                                    .submission_queue()
                                    .borrow()
                                    .cancellations
                                    .is_empty()
                                {
                                    Self::flush_post_consume_cancellations(&mut main_ring, &mut 0);
                                }
                                if sock_ring.is_none() {
                                    sock_ring = self.socket_ring().map(|ring| ring.borrow_mut());
                                }
                                if let Some(sock_ring) = sock_ring.as_deref_mut() {
                                    if !sock_ring.submission_queue().borrow().is_empty()
                                        || sock_ring.needs_kernel_enter()
                                    {
                                        flush_cancellations!(into &mut 0; sock_ring);
                                        flush_rings!(sock_ring)?;
                                        sock_ring.flush_pending_taskrun()?;
                                        consume_rings!(into &mut 0; sock_ring);
                                        Self::flush_post_consume_cancellations_both(
                                            &mut main_ring,
                                            sock_ring,
                                            &mut 0,
                                        );
                                    }
                                }
                            } else {
                                flush_cancellations!(into &mut 0; lat_ring, poll_ring, main_ring);
                                flush_rings!(lat_ring, poll_ring, main_ring)?;
                                consume_rings!(into &mut 0; lat_ring, poll_ring, main_ring);
                                if !main_ring
                                    .submission_queue()
                                    .borrow()
                                    .cancellations
                                    .is_empty()
                                {
                                    Self::flush_post_consume_cancellations(&mut main_ring, &mut 0);
                                }
                                if sock_ring.is_none() {
                                    sock_ring = self.socket_ring().map(|ring| ring.borrow_mut());
                                }
                                if let Some(sock_ring) = sock_ring.as_deref_mut() {
                                    if !sock_ring.is_idle() {
                                        flush_cancellations!(into &mut 0; sock_ring);
                                        flush_rings!(sock_ring)?;
                                        sock_ring.flush_pending_taskrun()?;
                                        consume_rings!(into &mut 0; sock_ring);
                                        Self::flush_post_consume_cancellations_both(
                                            &mut main_ring,
                                            sock_ring,
                                            &mut 0,
                                        );
                                    }
                                }
                            }
                        }
                        Ok(())
                    },
                )?;
                if !direct_sleep_ok {
                    should_sleep = false;
                }
                main_ring = self.main_ring.borrow_mut();
                lat_ring = self.latency_ring.borrow_mut();
            }
            if lat_ring.waiting_kernel_submission() > 0 {
                flush_cancellations!(into &mut 0; lat_ring);
                flush_rings!(lat_ring)?;
                consume_rings!(into &mut 0; lat_ring);
            }
            Settled(())
        } else {
            settled
        };

        if let PreemptAction::Rearm(preempt) =
            self.observe_preempt_timer(&preempt_timer, settled).decide()
        {
            let now = Instant::now();
            let fires_by = now.checked_add(preempt);
            self.latency_preemption_armed_for.set(Some(preempt));
            self.latency_preemption_fires_by.set(fires_by);
            if self.latency_timer_beyond.get().is_none()
                && self.latency_timer_armed_for.get().is_none()
                && preempt >= Self::LAZY_PREEMPT_MIN_DURATION
            {
                if let Some(deadline) = fires_by {
                    if let Some(prev) = self.latency_preemption_timeout_src.take() {
                        drop(prev);
                        flush_cancellations!(into &mut 0; lat_ring);
                        flush_rings!(lat_ring)?;
                    }
                    self.lazy_preempt_deadline.set(Some(deadline));
                    self.lazy_preempt_checks.set(0);
                    self.lazy_preempt_expired.set(false);
                } else {
                    self.arm_kernel_preempt_timer(
                        &mut lat_ring,
                        &mut main_ring,
                        preempt,
                        now,
                        fires_by,
                    )?;
                }
            } else {
                self.arm_kernel_preempt_timer(
                    &mut lat_ring,
                    &mut main_ring,
                    preempt,
                    now,
                    fires_by,
                )?;
            }
        }

        Ok(should_sleep)
    }

    /// Minimum preemption slice eligible for lazy userspace deadline tracking.
    const LAZY_PREEMPT_MIN_DURATION: Duration = Duration::from_millis(1);

    /// Number of `need_preempt()` polls within a slice before a lazy preemption
    /// timer is promoted to a kernel `IORING_OP_TIMEOUT` so sustained loops
    /// keep the 2 ns CQ-ring check.
    const LAZY_PREEMPT_PROMOTE_CHECKS: u8 = 16;

    /// Minimum remaining slice time worth submitting a promoted kernel timeout.
    const LAZY_PREEMPT_MIN_PROMOTE_REMAINING: Duration = Duration::from_micros(250);

    fn arm_kernel_preempt_timer(
        &self,
        lat_ring: &mut SleepableRing,
        main_ring: &mut SleepableRing,
        preempt: Duration,
        now: Instant,
        fires_by: Option<Instant>,
    ) -> io::Result<()> {
        self.lazy_preempt_deadline.set(None);
        self.lazy_preempt_checks.set(0);
        self.lazy_preempt_expired.set(false);
        self.latency_preemption_timeout_src
            .set(Some(lat_ring.prepare_latency_preemption_timer(preempt)));
        self.arm_latency_timer_beyond(lat_ring, now, fires_by);
        flush_cancellations!(into &mut 0; lat_ring);
        flush_rings!(lat_ring, main_ring)?;
        Ok(())
    }

    #[inline]
    fn lazy_preempt_is_expired(&self) -> bool {
        if self.lazy_preempt_expired.get() {
            return true;
        }
        self.lazy_preempt_deadline
            .get()
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Checks whether a lazily-armed preemption deadline has expired, promoting
    /// to a kernel `IORING_OP_TIMEOUT` once the slice makes
    /// [`Self::LAZY_PREEMPT_PROMOTE_CHECKS`] polls.
    #[inline(always)]
    pub(crate) fn check_lazy_preempt(&self) -> bool {
        if self.lazy_preempt_deadline.get().is_none() {
            return false;
        }
        self.check_lazy_preempt_slow()
    }

    /// Converts an `Instant` deadline into an absolute `CLOCK_MONOTONIC`
    /// `Duration` suitable for `IORING_OP_TIMEOUT | IORING_TIMEOUT_ABS` without
    /// drifting later across deschedules.
    ///
    /// Samples `CLOCK_MONOTONIC` before `Instant::now()` so any stall between
    /// the two reads can only make the resulting absolute timestamp slightly
    /// earlier, never later than `deadline`.
    fn monotonic_abs_deadline_for(deadline: Instant) -> MonotonicDeadline {
        let Ok(ts) = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC) else {
            return MonotonicDeadline::Unavailable;
        };
        let (Ok(secs), Ok(nanos)) = (u64::try_from(ts.tv_sec()), u32::try_from(ts.tv_nsec()))
        else {
            return MonotonicDeadline::Unavailable;
        };
        if nanos >= 1_000_000_000 {
            return MonotonicDeadline::Unavailable;
        }
        let mono_now = Duration::new(secs, nanos);
        let now = Instant::now();
        if now >= deadline {
            return MonotonicDeadline::Expired;
        }
        let remaining = deadline.saturating_duration_since(now);
        let Some(abs) = mono_now.checked_add(remaining) else {
            return MonotonicDeadline::Unavailable;
        };
        if i64::try_from(abs.as_secs()).is_err() {
            return MonotonicDeadline::Unavailable;
        }
        MonotonicDeadline::At(abs)
    }

    #[cold]
    #[inline(never)]
    fn check_lazy_preempt_slow(&self) -> bool {
        let Some(deadline) = self.lazy_preempt_deadline.get() else {
            return false;
        };
        if self.lazy_preempt_expired.get() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            self.lazy_preempt_expired.set(true);
            return true;
        }
        let checks = self.lazy_preempt_checks.get().saturating_add(1);
        if checks >= Self::LAZY_PREEMPT_PROMOTE_CHECKS
            && deadline.saturating_duration_since(now) >= Self::LAZY_PREEMPT_MIN_PROMOTE_REMAINING
        {
            match Self::monotonic_abs_deadline_for(deadline) {
                MonotonicDeadline::Expired => {
                    self.lazy_preempt_expired.set(true);
                    return true;
                }
                MonotonicDeadline::Unavailable => {}
                MonotonicDeadline::At(abs_deadline) => {
                    if let Ok(mut lat_ring) = self.latency_ring.try_borrow_mut() {
                        if let Some(src) = lat_ring.try_submit_timeout_direct_abs(abs_deadline) {
                            if Instant::now() >= deadline {
                                drop(src);
                                self.lazy_preempt_expired.set(true);
                                return true;
                            }
                            self.lazy_preempt_deadline.set(None);
                            self.lazy_preempt_checks.set(0);
                            self.latency_preemption_timeout_src.set(Some(src));
                            return false;
                        }
                    }
                }
            }
        }
        self.lazy_preempt_checks.set(checks);
        false
    }

    /// Gives up the held timer unless it is exactly the preempt timer still
    /// wanted, and this `wait` cannot park. A user timer left by a park is
    /// never kept, and a park would give the timer up anyway, too late for its
    /// cancellation to be flushed before the sleep it would then cut short.
    ///
    /// Called before the flush so a discarded timer's cancellation leaves with
    /// it. Deliberately not a decision: it only ever gives up, never installs.
    fn discard_unusable_preempt_timer(&self, wanted: Option<Duration>, may_sleep: bool) {
        let keep_lazy = !may_sleep
            && wanted.is_some()
            && self.latency_preemption_armed_for.get() == wanted
            && !self.lazy_preempt_expired.get()
            && self
                .lazy_preempt_deadline
                .get()
                .is_some_and(|deadline| Instant::now() < deadline);
        if !keep_lazy {
            self.lazy_preempt_deadline.set(None);
            self.lazy_preempt_checks.set(0);
            self.lazy_preempt_expired.set(false);
        }
        match self.latency_preemption_timeout_src.take() {
            Some(src)
                if !may_sleep
                    && src.result().is_none()
                    && wanted.is_some()
                    && self.latency_preemption_armed_for.get() == wanted =>
            {
                self.latency_preemption_timeout_src.set(Some(src));
            }
            unusable => {
                drop(unusable);
                if !keep_lazy {
                    self.latency_preemption_armed_for.set(None);
                    self.latency_preemption_fires_by.set(None);
                }
            }
        }
    }

    /// Keeps a timeout on the latency ring armed for `deadline`, the earliest
    /// timer registered from a `Latency::Matters` queue, if the preempt timer
    /// would not end the slice before it. `deadline` comes with how far away
    /// it was when the pass read the clock, which is what is armed.
    ///
    /// A deadline further away than `preempt` is not armed yet: the preempt
    /// timer brings another pass before it, which looks again. Most such
    /// timers are I/O timeouts that are withdrawn long before they are due,
    /// and arming each would cost a submission and a cancellation for
    /// nothing. With no preempt timer wanted, the executor is about to park,
    /// and the user timer wakes it in time.
    ///
    /// One still armed for the same deadline is kept, so a deadline costs one
    /// arm however many passes it spans, and it stays armed across a park,
    /// which has to wake for it anyway. One that fired, or was armed for
    /// another deadline, is given up. One that fired while the wheel still
    /// lists its deadline is recorded: the timer it stood for came due after
    /// the pass read the wheel, so nothing has woken its task yet.
    /// Called before the flush, so the cancellation and the new timeout leave
    /// with it. What is armed is what remains until the deadline as it is
    /// armed; the remaining time handed in, read before the drain, only
    /// decides. A deadline it puts out of reach is looked at again if the
    /// pass re-arms the preempt timer, which then fires later than the one
    /// the decision assumed.
    ///
    /// A timeout a registration armed since the pass began is kept too, if
    /// due no later than `deadline`: a waker the pass ran before it drained
    /// the rings can have registered its timer after the pass read the wheel.
    #[inline(always)]
    fn refresh_latency_timer(
        &self,
        ring: &mut SleepableRing,
        deadline: Option<(Instant, Duration)>,
        preempt: Option<Duration>,
    ) {
        if self.latency_timer_armed_for.get().is_none() && !self.latency_timer_hastened.get() {
            match deadline {
                None => {
                    self.latency_timer_beyond.set(None);
                    return;
                }
                Some((at, left)) if preempt.is_none_or(|slice| left > slice) => {
                    self.latency_timer_beyond.set(Some(at));
                    return;
                }
                Some(_) => {}
            }
        }
        self.refresh_armed_latency_timer(ring, deadline, preempt);
    }

    /// [`Self::refresh_latency_timer`] when a timeout is held or one is to be
    /// armed, kept out of the passes that need neither.
    #[inline(never)]
    fn refresh_armed_latency_timer(
        &self,
        ring: &mut SleepableRing,
        deadline: Option<(Instant, Duration)>,
        preempt: Option<Duration>,
    ) {
        let hastened = self.latency_timer_hastened.replace(false);
        self.latency_timer_beyond.set(None);
        let (deadline, remaining) = (deadline.map(|(at, _)| at), deadline.map(|(_, left)| left));
        if let Some(held) = self.latency_timer_src.take() {
            let fired = held.result().is_some();
            let armed_for = self.latency_timer_armed_for.get();
            let listed = armed_for == deadline;
            let newer = hastened
                && armed_for.is_some_and(|armed| deadline.is_none_or(|wanted| armed <= wanted));
            if !fired && (listed || newer) {
                self.latency_timer_src.set(Some(held));
                return;
            }
            if fired && listed {
                self.latency_timer_reaped.set(true);
            }
        }
        let within = remaining.is_some_and(|left| preempt.is_some_and(|slice| left <= slice));
        let arm = deadline.filter(|_| within);
        if !within {
            self.latency_timer_beyond.set(deadline);
        }
        self.latency_timer_armed_for.set(arm);
        if let Some(deadline) = arm {
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.latency_timer_src
                .set(Some(ring.prepare_latency_preemption_timer(remaining)));
        }
    }

    /// Arms the latency timeout for the deadline the pass left out of reach,
    /// if the preempt timer just re-armed at `now` fires after it, at
    /// `fires_by`. The pass decided on a time read before its drain, so a
    /// deadline that was then beyond the preempt timer can be inside the one
    /// re-armed after it.
    fn arm_latency_timer_beyond(
        &self,
        ring: &mut SleepableRing,
        now: Instant,
        fires_by: Option<Instant>,
    ) {
        let Some(deadline) = self.latency_timer_beyond.take() else {
            return;
        };
        if fires_by.is_some_and(|fires| fires <= deadline) {
            return;
        }
        if let Some(held) = self.latency_timer_src.take() {
            self.latency_timer_src.set(Some(held));
            return;
        }
        self.latency_timer_armed_for.set(Some(deadline));
        self.latency_timer_src.set(Some(
            ring.prepare_latency_preemption_timer(deadline.saturating_duration_since(now)),
        ));
    }

    /// Arms a latency timeout `latency` from now if the preempt timer armed
    /// would end the running slice later than that, as when a queue of that
    /// latency is created during the slice: it arms as for a latency timer
    /// registered then, deferral included. With no preempt timer armed no
    /// slice is bounded by one, and the next pass arms the right one.
    pub(crate) fn tighten_preempt_timer(&self, latency: Duration) -> io::Result<()> {
        if self
            .latency_preemption_armed_for
            .get()
            .is_none_or(|armed| armed <= latency)
        {
            return Ok(());
        }
        if let Some(deadline) = self.lazy_preempt_deadline.get() {
            if let Some(new_deadline) = Instant::now().checked_add(latency) {
                if new_deadline < deadline {
                    self.lazy_preempt_deadline.set(Some(new_deadline));
                    self.latency_preemption_fires_by.set(Some(new_deadline));
                }
            }
            return Ok(());
        }
        match Instant::now().checked_add(latency) {
            Some(deadline) => self.hasten_latency_timer(deadline),
            None => Ok(()),
        }
    }

    /// Whether a latency timer was deferred since this was last asked, and
    /// forgets it.
    pub(crate) fn take_deferred_latency_timer(&self) -> bool {
        self.latency_timer_deferred.replace(false)
    }

    /// Whether the preempt timeout held is still to fire. One a drain consumed
    /// has fired, though the fields describing it stay set until the pass
    /// ends.
    fn preempt_timer_pending(&self) -> bool {
        let held = self.latency_preemption_timeout_src.take();
        let kernel_pending = held.as_ref().is_some_and(|held| held.result().is_none());
        self.latency_preemption_timeout_src.set(held);
        if kernel_pending {
            return true;
        }
        if self.lazy_preempt_expired.get() {
            return false;
        }
        self.lazy_preempt_deadline
            .get()
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    /// Forgets what an earlier pass recorded about latency timers, as a pass
    /// begins.
    pub(crate) fn begin_pass(&self) {
        self.latency_timer_deferred.set(false);
        self.latency_timer_reaped.set(false);
        self.latency_timer_hastened.set(false);
    }

    /// Whether a latency timeout fired and its completion was consumed in this
    /// pass, whether the pass still holds it or gave it up. Either way it is
    /// forgotten, so that the next pass does not report it again.
    pub(crate) fn latency_timer_fired(&self) -> bool {
        let held = self.latency_timer_src.take();
        let fired = held.as_ref().is_some_and(|held| held.result().is_some());
        if fired {
            self.latency_timer_armed_for.set(None);
        } else {
            self.latency_timer_src.set(held);
        }
        self.latency_timer_reaped.replace(false) || fired
    }

    /// Arms the latency timer at once for `deadline`, that of a timer just
    /// registered from a `Latency::Matters` queue, if neither the preempt
    /// timer nor the timeout armed already would end the running slice by
    /// then. An earlier latency timer that is not armed was further away than
    /// the preempt timer when the last pass looked, so it cannot be the one
    /// to arm in that case. The common case, a pass due before `deadline`,
    /// reads no clock.
    ///
    /// The next pass would arm it otherwise, but that pass comes when the
    /// slice ends, as late as the preempt timer allows, which a latency queue
    /// keeps no longer than its latency. A timer due sooner would be noticed
    /// late by the difference. Arming now costs a submission, so it is done
    /// only when the pass would come too late. The armed timeout given up is cancelled with the next pass's
    /// cancellations: flushing them here would consume the latency ring's
    /// completions, and with them a fired preempt timer's.
    ///
    /// A ring that `wait` holds, while its wakers run, is left alone and the
    /// timer recorded as deferred: that pass read the earliest deadline before
    /// any waker ran, so it arms nothing for this one, and the reactor makes
    /// the pass again. A submission the kernel refuses is left for the next
    /// pass to flush, and to report.
    pub(crate) fn hasten_latency_timer(&self, deadline: Instant) -> io::Result<()> {
        let pass_comes_first = self.preempt_timer_pending()
            && self.latency_preemption_armed_for.get().is_some()
            && self
                .latency_preemption_fires_by
                .get()
                .is_some_and(|fires| fires <= deadline);
        if pass_comes_first {
            return Ok(());
        }
        if let Some(held) = self.latency_timer_src.take() {
            let armed_in_time = held.result().is_none()
                && self
                    .latency_timer_armed_for
                    .get()
                    .is_some_and(|armed| armed <= deadline);
            self.latency_timer_src.set(Some(held));
            if armed_in_time {
                return Ok(());
            }
        }
        let Ok(mut ring) = self.latency_ring.try_borrow_mut() else {
            self.latency_timer_deferred.set(true);
            return Ok(());
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        drop(self.latency_timer_src.take());
        self.latency_timer_armed_for.set(Some(deadline));
        self.latency_timer_hastened.set(true);
        self.latency_timer_src
            .set(Some(ring.prepare_latency_preemption_timer(remaining)));
        flush_rings!(ring)?;
        Ok(())
    }

    /// Reads the held timer and what is wanted into one [`PreemptObservation`].
    ///
    /// Takes [`Settled`] by value, and calls `preempt_timer` itself rather than
    /// being handed an answer, so neither half can have been read before the
    /// last drain.
    ///
    /// A timer that has fired is given up here rather than reported, so
    /// `armed_for` means "armed and still able to fire" and the decision needs
    /// no second field to say which.
    fn observe_preempt_timer<Preempt>(
        &self,
        preempt_timer: Preempt,
        _settled: Settled,
    ) -> PreemptObservation
    where
        Preempt: Fn() -> Option<Duration>,
    {
        let wanted = preempt_timer();
        let armed_for = match self.latency_preemption_timeout_src.take() {
            Some(src) if src.result().is_none() => {
                let armed_for = self.latency_preemption_armed_for.get();
                self.latency_preemption_timeout_src.set(Some(src));
                armed_for
            }
            fired => {
                drop(fired);
                if self.lazy_preempt_deadline.get().is_some_and(|deadline| {
                    !self.lazy_preempt_expired.get() && Instant::now() < deadline
                }) {
                    self.latency_preemption_armed_for.get()
                } else {
                    self.lazy_preempt_deadline.set(None);
                    self.lazy_preempt_checks.set(0);
                    self.lazy_preempt_expired.set(false);
                    self.latency_preemption_armed_for.set(None);
                    self.latency_preemption_fires_by.set(None);
                    None
                }
            }
        };
        PreemptObservation { armed_for, wanted }
    }

    pub(crate) fn flush_syscall_thread(&self) -> usize {
        self.blocking_thread.flush()
    }

    /// The status must not outlive the ring, and the `Reactor` that stores it
    /// owns this whole structure. Bound to a local first because the
    /// `CompletionQueue` it comes from only borrows `lat_ring`.
    pub(crate) fn preempt_status(&self) -> CompletionStatus {
        let mut lat_ring = self.latency_ring.borrow_mut();
        let status = unsafe { lat_ring.ring.completion().status() };
        status
    }

    /// RAII-truncate asynchronously files that required it, e.g. because of
    /// padded writes, but were not closed explicitly.
    ///
    /// Actually synchronous for now!
    pub(crate) fn async_truncate(&self, fd: RawFd, size: u64) {
        let _ = sys::truncate_file(fd, size);
    }

    /// RAII-close asynchronously files that were not closed explicitly.
    /// We can't do this through a Source, because the Source will be dropped
    /// when the file is dropped.
    pub(crate) fn async_close(&self, fd: RawFd) {
        let q = self.main_ring.borrow_mut().submission_queue();
        let mut queue = q.borrow_mut();
        queue.submissions.push_back(UringDescriptor {
            args: UringOpDescriptor::Close,
            fd,
            flags: squeue::Flags::empty(),
            user_data: 0,
        });
    }

    /// Dispatch requests according to the following rules:
    /// * Disk reads/writes go to the poll ring if possible, or the main ring
    ///   otherwise;
    /// * Network Rx and connect/accept go the latency ring;
    /// * Every other request are dispatched to the main ring;
    ///
    /// We avoid putting requests that come in high numbers on the latency
    /// ring because the more request we issue there, the less effective it
    /// becomes.
    pub(crate) fn ring_for_source(&self, source: &Source) -> RefMut<'_, dyn UringCommon> {
        match &*source.source_type() {
            SourceType::Read(p, _) | SourceType::Write(p, _) => match p {
                PollableStatus::Pollable => self.poll_ring.borrow_mut(),
                PollableStatus::NonPollable(_) => self.main_ring.borrow_mut(),
            },
            SourceType::RecvMulti(_) => self
                .socket_ring()
                .expect("a multishot receive is armed only through the socket ring's buffers")
                .borrow_mut(),
            SourceType::PollMulti(_) => {
                let on_main = source
                    .inner
                    .borrow()
                    .enqueued
                    .as_ref()
                    .is_some_and(|e| Rc::ptr_eq(&e.queue, &self.main_queue));
                if on_main {
                    self.main_ring.borrow_mut()
                } else {
                    self.socket_ring().unwrap_or(&self.main_ring).borrow_mut()
                }
            }
            SourceType::SockRecv(_)
            | SourceType::SockRecvMsg(_, _)
            | SourceType::Accept
            | SourceType::Connect(_, _) => self.latency_ring.borrow_mut(),
            SourceType::Invalid => {
                unreachable!("called ring_for_source on invalid source")
            }
            _ => self.main_ring.borrow_mut(),
        }
    }

    /// Counts one read that the task queue of index `sharer` was served by
    /// sharing `source`, under the ring `source` was read on. It borrows no
    /// ring, so it can be called from a waker run as that read completes.
    pub(crate) fn count_reused_read(
        &self,
        source: &Source,
        sharer: usize,
        result: &io::Result<usize>,
    ) {
        let Some(reused) = source.stats_collection().and_then(|x| x.reused) else {
            return;
        };
        let mut stats = self.result_stats_for(source).borrow_mut();
        reused(result, &mut stats.all, 1);
        reused(result, stats.task_queues.entry(sharer).or_default(), 1);
    }

    /// Records the latencies of `source`, whose result is being taken, under
    /// the ring it ran on and the task queue that asked for it: the one of
    /// index `sharer`, or else the one that issued it. It borrows no ring
    /// either.
    pub(crate) fn record_latency(
        &self,
        source: &Source,
        sharer: Option<usize>,
        latency: crate::sys::source::LatencyCollectionFn,
        pre_lat: Duration,
        io_lat: Duration,
        post_lat: Duration,
    ) {
        let queue = sharer.or_else(|| source.task_queue().map(|queue| queue.index()));
        let mut stats = self.result_stats_for(source).borrow_mut();
        latency(pre_lat, io_lat, post_lat, &mut stats.all);
        if let Some(queue) = queue {
            let stats = stats.task_queues.entry(queue).or_default();
            latency(pre_lat, io_lat, post_lat, stats);
        }
    }

    fn result_stats_for(&self, source: &Source) -> &RefCell<ResultStats> {
        match &*source.source_type() {
            SourceType::Read(PollableStatus::Pollable, _)
            | SourceType::Write(PollableStatus::Pollable, _) => &self.poll_results,
            _ => &self.main_results,
        }
    }

    /// The socket ring reports under the latency ring, whose work it took
    /// over, so [`IoStats`] keeps its three fields.
    pub fn io_stats(&self) -> IoStats {
        let mut lat = std::mem::take(&mut self.latency_ring.borrow_mut().stats);
        if let Some(sock) = self.socket_ring() {
            let sock = std::mem::take(&mut sock.borrow_mut().stats);
            lat = [&lat, &sock].into_iter().sum();
        }
        lat.recv_buffers_exhausted = self.recv_buffers_exhausted.take();
        let mut main = std::mem::take(&mut self.main_ring.borrow_mut().stats);
        self.main_results.borrow_mut().take_all_into(&mut main);
        let mut poll = std::mem::take(&mut self.poll_ring.borrow_mut().stats);
        self.poll_results.borrow_mut().take_all_into(&mut poll);
        IoStats::new(main, lat, poll)
    }

    pub(crate) fn task_queue_io_stats(&self, h: &TaskQueueHandle) -> Option<IoStats> {
        let main = self
            .main_ring
            .borrow_mut()
            .task_queue_stats
            .get_mut(h)
            .map(std::mem::take);
        let lat = self
            .latency_ring
            .borrow_mut()
            .task_queue_stats
            .get_mut(h)
            .map(std::mem::take);
        let poll = self
            .poll_ring
            .borrow_mut()
            .task_queue_stats
            .get_mut(h)
            .map(std::mem::take);
        let sock = self.socket_ring().and_then(|ring| {
            ring.borrow_mut()
                .task_queue_stats
                .get_mut(h)
                .map(std::mem::take)
        });
        let (mut main, mut poll) = (main, poll);
        self.main_results
            .borrow_mut()
            .take_queue_into(h.index(), &mut main);
        self.poll_results
            .borrow_mut()
            .take_queue_into(h.index(), &mut poll);

        if let (None, None, None, None) = (&main, &lat, &poll, &sock) {
            None
        } else {
            let lat = match (lat, sock) {
                (Some(lat), Some(sock)) => [&lat, &sock].into_iter().sum(),
                (lat, sock) => lat.or(sock).unwrap_or_default(),
            };
            Some(IoStats::new(
                main.unwrap_or_default(),
                lat,
                poll.unwrap_or_default(),
            ))
        }
    }
}

/// Queues `source` into `ring`'s submission queue, registering it in
/// `source_map`.
///
/// # Safety
///
/// When `source` has a linked timeout configured, a cloned `PinnedTimespec`
/// (`Rc<KernelTimespec>`) is stored in `source_map` under a tagged
/// `LINK_TIMEOUT_USER_DATA_BIT` `user_data` and passed to the trailing
/// `IORING_OP_LINK_TIMEOUT` descriptor. `source_map` retains that handle until
/// the `LinkTimeout`'s own CQE retires (or `extract_one_chain` drains a
/// cancelled chain, or ring teardown drops all `IoUring` instances before
/// `source_map`), ensuring `ts_ptr` remains valid even if a partial kernel
/// submit splits the linked pair or `source` is dropped or reconfigured early.
fn queue_request_into_ring(
    ring: &mut (impl UringCommon + ?Sized),
    source: &Source,
    descriptor: UringOpDescriptor,
    source_map: &mut SourceMap,
) {
    queue_request_into_queue(ring.submission_queue(), source, descriptor, source_map);
}

fn queue_request_into_queue(
    q: ReactorQueue,
    source: &Source,
    descriptor: UringOpDescriptor,
    source_map: &mut SourceMap,
) {
    let mut inner = source.inner.borrow_mut();
    if records_latency(&inner) {
        inner.wakers.queued_at = Some(Instant::now());
    }
    drop(inner);
    let id = source_map.add_source(source, Rc::clone(&q));

    let timeout = source.timeout_pinned();
    let flags = if timeout.is_some() {
        squeue::Flags::IO_LINK
    } else {
        squeue::Flags::empty()
    };

    let mut queue = q.borrow_mut();
    queue.submissions.push_back(UringDescriptor {
        args: descriptor,
        fd: source.raw(),
        flags,
        user_data: to_user_data(id),
    });

    if let Some(ts) = timeout {
        let ts_ptr = ts.as_raw_ptr();
        let ud = source_map.add_link_timeout(ts);
        queue.submissions.push_back(UringDescriptor {
            args: UringOpDescriptor::LinkTimeout(ts_ptr),
            flags: squeue::Flags::empty(),
            fd: -1,
            user_data: ud,
        });
    }
}

/// Closes the descriptors whose close never reached a ring. Whoever queued
/// a close has already given the descriptor up, so nothing else will.
impl Drop for Reactor {
    fn drop(&mut self) {
        let queues = [
            self.main_ring.get_mut().submission_queue(),
            self.latency_ring.get_mut().submission_queue(),
            self.poll_ring.get_mut().submission_queue(),
        ];
        let socket_queue = self
            .socket_ring
            .get_mut()
            .map(|slot| Rc::clone(&slot.queue));
        for queue in queues.into_iter().chain(socket_queue) {
            for op in queue.borrow().submissions.iter() {
                if let UringOpDescriptor::Close = &op.args {
                    let _ = nix::unistd::close(op.fd);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::PoolPlacement;
    use futures_lite::{AsyncReadExt, AsyncWriteExt};
    use rusty_fork::rusty_fork_test;
    use std::time::Instant;

    use super::*;

    /// The probe list is the only thing standing between an unsupported
    /// kernel and an -EINVAL on a completion nobody is expecting, so it has
    /// to name every opcode fill_sqe can build.
    #[test]
    fn probes_every_opcode_glommio_submits() {
        let submitted = [
            opcode::Nop::CODE,
            opcode::Fsync::CODE,
            opcode::ReadFixed::CODE,
            opcode::WriteFixed::CODE,
            opcode::PollAdd::CODE,
            opcode::PollRemove::CODE,
            opcode::SendMsg::CODE,
            opcode::RecvMsg::CODE,
            opcode::Timeout::CODE,
            opcode::TimeoutRemove::CODE,
            opcode::Accept::CODE,
            opcode::LinkTimeout::CODE,
            opcode::Connect::CODE,
            opcode::Fallocate::CODE,
            opcode::OpenAt::CODE,
            opcode::Close::CODE,
            opcode::Statx::CODE,
            opcode::Read::CODE,
            opcode::Write::CODE,
            opcode::Send::CODE,
            opcode::Recv::CODE,
            opcode::AsyncCancel::CODE,
        ];

        for code in submitted {
            assert!(
                GLOMMIO_URING_OPS.iter().any(|(_, probed)| *probed == code),
                "opcode {code} is submitted but never probed"
            );
        }
    }

    /// The pool the builder asked for is the pool the latency ring holds.
    #[test]
    fn provided_buffers_follow_the_builder() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(64, 4096))
            .make()
            .unwrap();
        ex.run(async {
            assert_eq!(
                crate::executor().reactor().sys.provided_buffers(),
                Some((64, 4096))
            );
        });
    }

    /// A count that is not a power of two is kept: the kernel's rule is on
    /// the ring's entries, not on the buffers in it, and every buffer asked
    /// for is one the kernel can take.
    #[test]
    fn a_count_that_is_not_a_power_of_two_is_kept_and_usable() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(3, 16))
            .make()
            .unwrap();
        ex.run(async {
            assert_eq!(
                crate::executor().reactor().sys.provided_buffers(),
                Some((3, 16))
            );
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);
            for msg in [&b"aaaa"[..], b"bbbb", b"cccc"] {
                std::io::Write::write_all(&mut writer, msg).unwrap();
                settle(&reactor);
            }
            let (ready, _) = arrivals(&source);
            assert_eq!(
                ready.concat(),
                b"aaaabbbbcccc",
                "the third buffer was not usable"
            );
        });
    }

    /// The entry just before a sleep can deliver enough to an unread
    /// connection to throttle it. That cancellation is queued, not sent, so
    /// the pass must not sleep on it while the kernel keeps filling buffers.
    #[test]
    fn a_throttle_queued_just_before_a_sleep_is_not_slept_on() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), 16).unwrap();
            settle(&reactor);
            std::io::Write::write_all(&mut writer, &[7u8; 200]).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let started = Instant::now();
            let slept = reactor
                .sys
                .wait(
                    || None,
                    Some(Duration::from_millis(500)),
                    None,
                    true,
                    0,
                    || 0,
                )
                .unwrap();
            assert!(
                !slept && started.elapsed() < Duration::from_millis(250),
                "slept {:?} with the throttle's cancellation queued",
                started.elapsed()
            );
            drop(source);
        });
    }

    /// The throttle's cancellation reaches the stream as `ECANCELED`, not as
    /// the `ETIMEDOUT` a request its linked timeout cancelled is reported as,
    /// so a real `ETIMEDOUT` ending a throttled request stays distinguishable
    /// from it.
    #[test]
    fn a_throttled_multishot_source_ends_with_ecanceled() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), 16).unwrap();
            settle(&reactor);
            std::io::Write::write_all(&mut writer, &[7u8; 200]).unwrap();
            for _ in 0..50 {
                if source.result().is_some() {
                    break;
                }
                settle(&reactor);
            }
            let throttled = match &*source.source_type() {
                SourceType::RecvMulti(state) => state.throttled,
                other => panic!("not a multishot source: {other:?}"),
            };
            assert!(throttled, "200 bytes did not pass a 128 byte ceiling");
            let err = source
                .result()
                .expect("the throttled request never ended")
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECANCELED));
        });
    }

    /// A stale waker left behind by an abandoned pending read must not
    /// suppress ceiling throttling: the first over-ceiling completion still
    /// cancels the multishot request instead of letting a second arrival
    /// consume additional buffers from the shared pool.
    #[test]
    fn an_abandoned_multishot_read_still_throttles_on_first_over_ceiling_completion() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), 16).unwrap();
            settle(&reactor);

            source.add_waiter_single(std::task::Waker::noop());
            std::io::Write::write_all(&mut writer, &[9u8; 200]).unwrap();
            for _ in 0..50 {
                if source.result().is_some() {
                    break;
                }
                settle(&reactor);
            }
            let throttled = match &*source.source_type() {
                SourceType::RecvMulti(state) => state.throttled,
                other => panic!("not a multishot source: {other:?}"),
            };
            assert!(
                throttled,
                "stale waker suppressed throttling on first over-ceiling arrival"
            );
            let err = source
                .result()
                .expect("the throttled request with a stale waker never ended")
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECANCELED));
        });
    }

    /// A live suspended reader woken by an over-ceiling arrival gets a turn
    /// to drain before the deferred throttle recheck runs, so it stays armed
    /// and unthrottled without cancelling and re-arming on every large bundle.
    #[test]
    fn a_live_suspended_multishot_reader_is_not_throttled_by_an_over_ceiling_arrival() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = Rc::new(reactor.recv_multi(reader.as_raw_fd(), 16).unwrap());
            settle(&reactor);

            let woken = Rc::new(Cell::new(false));
            let registered = Rc::new(Cell::new(false));
            let reader_task = crate::spawn_local({
                let woken = woken.clone();
                let registered = registered.clone();
                let source = source.clone();
                async move {
                    std::future::poll_fn(|cx| {
                        let ready = match &*source.source_type() {
                            SourceType::RecvMulti(state) => state.queued(),
                            other => panic!("not a multishot source: {other:?}"),
                        };
                        if ready > 0 {
                            woken.set(true);
                            let mut drained = 0usize;
                            if let SourceType::RecvMulti(state) = &mut *source.source_type_mut() {
                                let mut buffers = state.buffers.borrow_mut();
                                while let Some(mut arrival) = state.ready.pop_front() {
                                    drained += arrival.len - arrival.taken;
                                    arrival.taken = arrival.len;
                                    arrival.return_consumed_bids(&mut buffers);
                                }
                                buffers.publish();
                                state.queued_bytes = 0;
                            }
                            std::task::Poll::Ready(drained)
                        } else {
                            source.add_waiter_single(cx.waker());
                            registered.set(true);
                            std::task::Poll::Pending
                        }
                    })
                    .await
                }
            });

            while !registered.get() {
                futures_lite::future::yield_now().await;
            }
            std::io::Write::write_all(&mut writer, &[5u8; 200]).unwrap();
            let drained = reader_task.await;
            assert!(woken.get());
            assert_eq!(drained, 200);

            settle(&reactor);
            let (armed, throttled) = match &*source.source_type() {
                SourceType::RecvMulti(state) => (state.armed, state.throttled),
                other => panic!("not a multishot source: {other:?}"),
            };
            assert!(
                armed && !throttled && source.result().is_none(),
                "live reader was throttled despite draining the over-ceiling arrival"
            );
        });
    }

    /// Even inside a normal `LocalExecutor::run` idle/wake cycle (where the
    /// non-sleeping `react` pass runs immediately after an idle wakeup before
    /// `run_task_queues`), a stale waker from an abandoned read still
    /// throttles after the task turn fails to drain the over-ceiling arrival.
    #[test]
    fn an_abandoned_multishot_read_throttles_across_executor_turns() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), 16).unwrap();
            crate::timer::sleep(Duration::from_millis(5)).await;

            source.add_waiter_single(std::task::Waker::noop());
            std::io::Write::write_all(&mut writer, &[9u8; 200]).unwrap();
            let start = Instant::now();
            while source.result().is_none() {
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "abandoned multishot read never throttled across executor turns"
                );
                crate::timer::sleep(Duration::from_millis(2)).await;
            }
            let throttled = match &*source.source_type() {
                SourceType::RecvMulti(state) => state.throttled,
                other => panic!("not a multishot source: {other:?}"),
            };
            assert!(throttled);
            let err = source.result().unwrap().unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECANCELED));
        });
    }

    /// A completion the kernel batches can be posted after one for a buffer
    /// it selected later, so the buffers a completion names are found where
    /// they sit in the ring's order, not assumed to be at its front.
    #[test]
    fn a_completion_for_a_later_buffer_may_come_first() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(4, 16))
            .make()
            .unwrap();
        ex.run(async {
            let buffers = crate::executor().reactor().sys.recv_buffers().unwrap();
            let mut buffers = buffers.borrow_mut();
            let (first, second) = (buffers.order[0], buffers.order[1]);
            assert_eq!(buffers.lent(second, 16).as_slice(), &[second]);
            assert_eq!(buffers.lent(first, 16).as_slice(), &[first]);
            buffers.give_back(first);
            buffers.give_back(second);
            buffers.publish();
            assert_eq!(buffers.held(), 0);
        });
    }

    /// Zero buffers means no ring registered at all.
    #[test]
    fn zero_provided_buffers_registers_nothing() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(0, 4096))
            .make()
            .unwrap();
        ex.run(async {
            assert_eq!(crate::executor().reactor().sys.provided_buffers(), None);
        });
    }

    /// Drives submission and completion without sleeping, the way a reactor
    /// pass does, after giving the kernel a moment to deliver.
    fn settle(reactor: &crate::reactor::Reactor) {
        std::thread::sleep(Duration::from_millis(20));
        let mut woke = 0;
        reactor.sys.poll_io(&mut woke).unwrap();
    }

    fn arrivals(source: &Source) -> (Vec<Vec<u8>>, bool) {
        match &*source.source_type() {
            SourceType::RecvMulti(state) => {
                let buffers = state.buffers.borrow();
                (
                    state
                        .ready
                        .iter()
                        .map(|a| {
                            let mut out = vec![0u8; a.len];
                            a.copy_to(&buffers, 0, &mut out);
                            out
                        })
                        .collect(),
                    state.armed,
                )
            }
            other => panic!("not a multishot source: {other:?}"),
        }
    }

    /// One request, a completion per arrival, and the kernel's end-of-file
    /// retires it with a zero result.
    #[test]
    fn a_multishot_source_queues_every_arrival_and_retires_on_eof() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);

            for msg in [&b"one"[..], b"two", b"three"] {
                std::io::Write::write_all(&mut writer, msg).unwrap();
                settle(&reactor);
            }
            let (ready, armed) = arrivals(&source);
            assert_eq!(ready.concat(), b"onetwothree");
            assert!(armed, "the kernel dropped the request before end of file");
            assert!(source.result().is_none(), "retired before end of file");
            let buffers = reactor.sys.recv_buffers().unwrap();
            assert_eq!(buffers.borrow().held(), ready.len());

            drop(writer);
            settle(&reactor);
            let (_, armed) = arrivals(&source);
            assert!(!armed);
            assert_eq!(source.result().unwrap().unwrap(), 0);

            drop(source);
            assert_eq!(buffers.borrow().held(), 0, "buffers leaked with the source");
        });
    }

    /// Running out of buffers ends the request rather than losing data: what
    /// arrived is queued, the rest is still in the socket for a re-armed
    /// request. A plain multishot ends with ENOBUFS; a bundled one ends on
    /// the arrival that took the last buffer.
    #[test]
    fn a_multishot_source_stops_with_enobufs_when_the_ring_runs_dry() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(2, 16))
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);

            for msg in [&b"aaaa"[..], b"bbbb", b"cccc"] {
                std::io::Write::write_all(&mut writer, msg).unwrap();
                settle(&reactor);
            }
            let (ready, armed) = arrivals(&source);
            assert!(!armed, "two buffers took three arrivals");
            assert_eq!(ready.concat(), b"aaaabbbb");
            match source.result().unwrap() {
                Err(err) => assert_eq!(err.raw_os_error(), Some(libc::ENOBUFS)),
                Ok(n) => assert_eq!(n, 4, "a bundled request ends with its last arrival"),
            }

            drop(source);
            let again = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);
            let (ready, armed) = arrivals(&again);
            assert!(armed);
            assert_eq!(ready.concat(), b"cccc");
        });
    }

    /// On a kernel that takes the flags, an executor with receive buffers
    /// has a socket ring and it defers its work; one without buffers has no
    /// such ring at all, and sleeps as it always did.
    #[test]
    fn the_socket_ring_exists_with_buffers_and_defers_its_task_work() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            assert!(crate::executor().reactor().sys.socket_ring_is_cooperative());
        });
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex.run(async {
            assert!(!crate::executor().reactor().sys.socket_ring_is_cooperative());
            crate::timer::Timer::new(Duration::from_millis(5)).await;
        });
    }

    /// An arrival from another thread that the kernel has not posted yet is
    /// still taken by an inline reap: the reap enters once between passes
    /// to run the deferred work.
    #[test]
    fn an_inline_reap_runs_pending_task_work() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .preempt_timer(Duration::from_secs(10))
            .make()
            .unwrap();
        ex.run(async {
            use std::os::fd::AsRawFd as _;
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);

            let peer = std::thread::spawn(move || {
                std::io::Write::write_all(&mut writer, b"from afar").unwrap();
                std::thread::sleep(Duration::from_millis(100));
            });
            let start = Instant::now();
            loop {
                reactor.reap_socket_completions().unwrap();
                if !arrivals(&source).0.is_empty() {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_millis(200),
                    "the reap never ran the pending task work"
                );
                let mut woke = 0;
                reactor.sys.poll_io(&mut woke).unwrap();
            }
            assert_eq!(arrivals(&source).0.concat(), b"from afar");
            peer.join().unwrap();
        });
    }

    /// A task that never enters the kernel still sees the preempt timer,
    /// which is why the timer stays on the plain latency ring and not on the
    /// ring that defers its work.
    #[test]
    fn a_spinning_task_is_still_preempted_beside_a_deferred_ring() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .preempt_timer(Duration::from_millis(2))
            .make()
            .unwrap();
        ex.run(async {
            crate::timer::Timer::new(Duration::from_millis(1)).await;
            let start = Instant::now();
            while !crate::executor().need_preempt() {
                assert!(
                    start.elapsed() < Duration::from_millis(500),
                    "no preemption in 500ms with a 2ms preempt timer"
                );
            }
            assert!(start.elapsed() < Duration::from_millis(100));
        });
    }

    /// A write larger than one buffer comes back whole over several, with
    /// every buffer accounted for. How many completions the kernel splits
    /// it into is its business: this kernel takes three full buffers in one
    /// and the 8-byte tail in another, so a bundle is an economy, not a
    /// promise.
    #[test]
    fn a_bundled_arrival_spans_buffers() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 64))
            .make()
            .unwrap();
        ex.run(async {
            use std::os::fd::AsRawFd as _;
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            let reactor = crate::executor().reactor();
            let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
            settle(&reactor);
            let message: Vec<u8> = (0..200u8).collect();
            std::io::Write::write_all(&mut writer, &message).unwrap();
            settle(&reactor);

            let (ready, armed) = arrivals(&source);
            assert!(armed);
            assert_eq!(ready.concat(), message);
            let buffers = reactor.sys.recv_buffers().unwrap();
            assert_eq!(
                buffers.borrow().held(),
                4,
                "200 bytes take four 64-byte buffers"
            );
            drop(source);
            settle(&reactor);
            assert_eq!(
                buffers.borrow().held(),
                0,
                "the cancellation's completion did not return the queued buffers"
            );
        });
    }

    /// Every buffer handed back lands in its own slot with its own address.
    #[test]
    fn provided_buffers_are_distinct() {
        let buffers;
        let ring = IoUring::new(8).unwrap();
        buffers = ProvidedBuffers::register(&ring, 8, 1024).unwrap();
        let addresses: std::collections::HashSet<usize> =
            (0..8).map(|bid| buffers.address(bid)).collect();
        assert_eq!(addresses.len(), 8);
        let sorted = {
            let mut v: Vec<usize> = addresses.into_iter().collect();
            v.sort();
            v
        };
        assert!(sorted.windows(2).all(|w| w[1] - w[0] == 1024));
    }

    /// Optional opcodes are probed too, and are not quietly required.
    ///
    /// An opcode in the required list refuses to start on a kernel without it.
    /// These four have a blocking fallback precisely so they do not, and the
    /// documented floor stays where it is. Moving one across would raise the
    /// floor to that opcode's kernel without anybody noticing.
    #[test]
    fn optional_opcodes_are_probed_and_stay_optional() {
        let optional = [
            opcode::RenameAt::CODE,
            opcode::UnlinkAt::CODE,
            opcode::MkDirAt::CODE,
            opcode::Ftruncate::CODE,
        ];

        for code in optional {
            assert!(
                GLOMMIO_OPTIONAL_URING_OPS
                    .iter()
                    .any(|(_, probed)| *probed == code),
                "optional opcode {code} is submitted but never probed"
            );
            assert!(
                !GLOMMIO_URING_OPS.iter().any(|(_, probed)| *probed == code),
                "optional opcode {code} is in the required list, which raises the kernel floor"
            );
        }
    }

    #[test]
    fn missing_opcodes_are_named_in_the_error() {
        let err = UringUnsupported::MissingOps(vec!["STATX", "CLOSE"]).to_string();
        assert!(err.contains("IORING_OP_STATX"), "{err}");
        assert!(err.contains("IORING_OP_CLOSE"), "{err}");
    }

    #[test]
    fn eperm_points_at_whatever_is_restricting_io_uring() {
        let err =
            UringUnsupported::SetupFailed(io::Error::from_raw_os_error(libc::EPERM)).to_string();
        let expected = match io_uring_disabled() {
            Some(1) => "kernel.io_uring_disabled=1",
            Some(2) => "kernel.io_uring_disabled=2",
            _ => "seccomp",
        };
        assert!(err.contains(expected), "{err}");
    }

    #[test]
    fn cancellations_beyond_one_ring_flush_together() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();

        let timers: Vec<Source> = (0..3 * 128)
            .map(|_| {
                let timer = Source::new(
                    IoRequirements::default(),
                    -1,
                    SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_secs(60)), 0),
                    None,
                    None,
                );
                let op = match &*timer.source_type() {
                    SourceType::Timeout(ts, events) => {
                        UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                    }
                    _ => unreachable!(),
                };
                queue_request_into_ring(
                    &mut *reactor.ring_for_source(&timer),
                    &timer,
                    op,
                    &mut reactor.source_map.borrow_mut(),
                );
                timer
            })
            .collect();
        let mut main_ring = reactor.main_ring.borrow_mut();
        let queue = main_ring.submission_queue();
        while !queue.borrow().submissions.is_empty() {
            main_ring.poll(&mut 0).unwrap();
        }

        drop(timers);
        assert_eq!(queue.borrow().cancellations.len(), 3 * 128);
        main_ring.flush_cancellations(&mut 0);

        assert!(queue.borrow().cancellations.is_empty());
    }

    #[test]
    fn sleeping_does_not_leave_ring_links_behind() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();

        let sleep_until_a_timer_fires = || {
            let timer = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_millis(5)), 0),
                None,
                None,
            );
            let op = match &*timer.source_type() {
                SourceType::Timeout(ts, events) => {
                    UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                }
                _ => unreachable!(),
            };
            queue_request_into_ring(
                &mut *reactor.ring_for_source(&timer),
                &timer,
                op,
                &mut reactor.source_map.borrow_mut(),
            );
            reactor.wait(|| None, None, None, true, 0, || 0).unwrap();
            assert!(timer.result().is_some());
        };
        let settled_sources = || {
            let mut last = usize::MAX;
            for _ in 0..100 {
                let now = reactor.source_map.borrow().occupied();
                if now == last {
                    break;
                }
                last = now;
                reactor.poll_io(&mut 0).unwrap();
            }
            last
        };

        sleep_until_a_timer_fires();
        let after_one_sleep = settled_sources();
        for _ in 0..4 {
            sleep_until_a_timer_fires();
        }

        assert_eq!(settled_sources(), after_one_sleep);
    }

    /// Dropping the in-flight `slow` timer mid-test cancels it.
    #[test]
    fn timeout_smoke_test() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();

        fn timeout_source(millis: u64) -> (Source, UringOpDescriptor) {
            let source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_millis(millis)), 0),
                None,
                None,
            );
            let op = match &*source.source_type() {
                SourceType::Timeout(ts, events) => {
                    UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                }
                _ => unreachable!(),
            };
            (source, op)
        }

        let (fast, op) = timeout_source(50);
        queue_request_into_ring(
            &mut *reactor.ring_for_source(&fast),
            &fast,
            op,
            &mut reactor.source_map.borrow_mut(),
        );

        let (slow, op) = timeout_source(150);
        queue_request_into_ring(
            &mut *reactor.ring_for_source(&slow),
            &slow,
            op,
            &mut reactor.source_map.borrow_mut(),
        );

        let (lethargic, op) = timeout_source(300);
        queue_request_into_ring(
            &mut *reactor.ring_for_source(&lethargic),
            &lethargic,
            op,
            &mut reactor.source_map.borrow_mut(),
        );

        let start = Instant::now();
        reactor.wait(|| None, None, None, true, 0, || 0).unwrap();
        let elapsed_ms = start.elapsed().as_millis();
        assert!((50..100).contains(&elapsed_ms));

        drop(slow);

        reactor.wait(|| None, None, None, true, 0, || 0).unwrap();
        let elapsed_ms = start.elapsed().as_millis();
        assert!((300..350).contains(&elapsed_ms));
    }

    /// Injects the state produced by a timer completion after the keep decision,
    /// covering both lazy (`>= 1ms`) and eager (`< 1ms`) rearm paths.
    #[test]
    fn review_rearms_timer_completed_during_drain() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        let duration = Duration::from_millis(100);
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::from_duration(duration), 0),
            None,
            None,
        );
        let original = source.inner.clone();
        reactor.latency_preemption_timeout_src.set(Some(source));
        reactor.latency_preemption_armed_for.set(Some(duration));
        reactor
            .wait_with_after_drain(
                || Some(duration),
                || None,
                None,
                false,
                true,
                0,
                || 0,
                |_| {
                    original.borrow_mut().wakers.result =
                        Some(Err(io::Error::from_raw_os_error(libc::ETIME)));
                },
            )
            .unwrap();
        assert!(
            reactor.latency_preemption_timeout_src.take().is_none(),
            "completed kernel timer was retained instead of dropped"
        );
        assert!(
            reactor.lazy_preempt_deadline.get().is_some(),
            "long preempt slice was not rearmed lazily after completed kernel timer"
        );
        assert_eq!(reactor.latency_preemption_armed_for.get(), Some(duration));

        let short = Duration::from_micros(500);
        let short_source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::from_duration(short), 0),
            None,
            None,
        );
        let short_original = short_source.inner.clone();
        reactor.lazy_preempt_deadline.set(None);
        reactor
            .latency_preemption_timeout_src
            .set(Some(short_source));
        reactor.latency_preemption_armed_for.set(Some(short));
        reactor
            .wait_with_after_drain(
                || Some(short),
                || None,
                None,
                false,
                true,
                0,
                || 0,
                |_| {
                    short_original.borrow_mut().wakers.result =
                        Some(Err(io::Error::from_raw_os_error(libc::ETIME)));
                },
            )
            .unwrap();
        let current = reactor.latency_preemption_timeout_src.take().unwrap();
        assert!(
            current.result().is_none(),
            "completed short timer was retained instead of rearmed"
        );
        assert!(
            !std::ptr::eq(&*short_original, &*current.inner),
            "short timer source was not replaced"
        );
        reactor.latency_preemption_timeout_src.set(Some(current));
    }

    /// Injects the timeout change produced by waking a latency-sensitive queue.
    #[test]
    fn review_refreshes_timeout_after_drain() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        let long = Duration::from_millis(100);
        let short = Duration::from_millis(1);
        let requested = Cell::new(long);
        reactor
            .wait_with_after_drain(
                || Some(requested.get()),
                || None,
                None,
                false,
                true,
                0,
                || 0,
                |_| requested.set(short),
            )
            .unwrap();
        assert_eq!(reactor.latency_preemption_armed_for.get(), Some(short));
    }

    /// `process_remote_channels` runs after `wanted` was read, and work
    /// arriving there can activate a latency-sensitive queue.
    #[test]
    fn refreshes_timeout_after_remote_channels() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        let long = Duration::from_millis(100);
        let short = Duration::from_millis(1);
        let requested = Cell::new(long);
        reactor
            .wait(
                || Some(requested.get()),
                None,
                None,
                true,
                0,
                || {
                    requested.set(short);
                    1
                },
            )
            .unwrap();
        assert_eq!(reactor.latency_preemption_armed_for.get(), Some(short));
    }

    /// A latency deadline as a pass hands it to `wait`: with what remains
    /// until it, read now.
    fn until(deadline: Instant) -> Option<(Instant, Duration)> {
        Some((deadline, deadline.saturating_duration_since(Instant::now())))
    }

    /// A reactor with nothing registered, for the latency timer tests.
    fn bare_reactor() -> Reactor {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap()
    }

    /// The source of the latency timer, and the deadline it is armed for.
    fn held_latency_timer(reactor: &Reactor) -> Option<(Pin<Rc<RefCell<InnerSource>>>, Instant)> {
        let held = reactor.latency_timer_src.take()?;
        let inner = held.inner.clone();
        reactor.latency_timer_src.set(Some(held));
        Some((inner, reactor.latency_timer_armed_for.get().unwrap()))
    }

    /// Marks the latency timeout held as fired and its completion consumed,
    /// as a drain would, without waiting for the kernel.
    fn fire_latency_timer(reactor: &Reactor) {
        let (armed, _) = held_latency_timer(reactor).expect("a latency timeout is held");
        armed.borrow_mut().wakers.result = Some(Err(io::Error::from_raw_os_error(libc::ETIME)));
    }

    /// A pass keeps the latency timer armed for an unchanged deadline,
    /// replaces it for an earlier one, leaves one further away than the
    /// preempt timer unarmed, and replaces one that fired even when the
    /// deadline it is asked for is the same.
    #[test]
    fn a_pass_keeps_replaces_or_skips_the_latency_timer() {
        let reactor = bare_reactor();
        let slice = Some(Duration::from_secs(60));
        let pass = |deadline: Instant, preempt: Option<Duration>| {
            reactor
                .wait(|| preempt, None, until(deadline), false, 0, || 0)
                .unwrap();
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(20);
        pass(later, slice);
        let (armed, at) = held_latency_timer(&reactor).expect("armed within the slice");
        assert_eq!(at, later);
        pass(later, slice);
        let (kept, _) = held_latency_timer(&reactor).unwrap();
        assert!(
            std::ptr::eq(&*armed, &*kept),
            "an unchanged deadline was rearmed"
        );

        let sooner = now + Duration::from_secs(10);
        pass(sooner, slice);
        assert_eq!(held_latency_timer(&reactor).map(|(_, at)| at), Some(sooner));

        pass(later, Some(Duration::from_millis(1)));
        assert!(
            held_latency_timer(&reactor).is_none(),
            "a deadline past the preempt timer was armed"
        );

        let due = Instant::now() + Duration::from_millis(1);
        pass(due, slice);
        let (first, _) = held_latency_timer(&reactor).unwrap();
        first.borrow_mut().wakers.result = Some(Err(io::Error::from_raw_os_error(libc::ETIME)));
        assert!(
            reactor.latency_timer_fired(),
            "a completion the wait drained went unseen"
        );
        pass(due, slice);
        let (second, _) = held_latency_timer(&reactor).unwrap();
        assert!(
            !std::ptr::eq(&*first, &*second),
            "a timer that fired was kept for the same deadline"
        );
    }

    /// A latency timeout that fired before the pass drained the ring is still
    /// reported after the pass dropped it, so that the reactor makes the pass
    /// again for the timer it stood for.
    #[test]
    fn a_latency_timeout_reaped_by_the_pass_is_still_reported() {
        let reactor = bare_reactor();
        let due = Instant::now() + Duration::from_secs(10);
        reactor
            .wait(
                || Some(Duration::from_secs(60)),
                None,
                until(due),
                false,
                0,
                || 0,
            )
            .unwrap();
        fire_latency_timer(&reactor);
        reactor
            .wait(|| None, None, until(due), false, 0, || 0)
            .unwrap();
        assert!(
            held_latency_timer(&reactor).is_none(),
            "the pass kept a timeout that fired"
        );
        assert!(
            reactor.latency_timer_fired(),
            "a timeout the pass drained and dropped went unreported"
        );
    }

    /// A latency timeout that fired is reported once: the pass made again
    /// for it does not report it a second time as it gives it up.
    #[test]
    fn a_fired_latency_timeout_is_reported_once() {
        let reactor = bare_reactor();
        let due = Instant::now() + Duration::from_secs(10);
        reactor
            .wait(
                || Some(Duration::from_secs(60)),
                None,
                until(due),
                false,
                0,
                || 0,
            )
            .unwrap();
        fire_latency_timer(&reactor);
        assert!(reactor.latency_timer_fired());
        reactor
            .wait(|| None, None, until(due), false, 0, || 0)
            .unwrap();
        assert!(
            !reactor.latency_timer_fired(),
            "the same completion was reported twice"
        );
    }

    /// A latency timeout reaped by a pass that already woke the timer it stood
    /// for is not reported: the pass's own wheel read handled it.
    #[test]
    fn a_latency_timeout_for_a_handled_timer_is_not_reported() {
        let reactor = bare_reactor();
        let due = Instant::now() + Duration::from_secs(10);
        reactor
            .wait(
                || Some(Duration::from_secs(60)),
                None,
                until(due),
                false,
                0,
                || 0,
            )
            .unwrap();
        fire_latency_timer(&reactor);
        reactor
            .wait(|| Some(Duration::from_secs(60)), None, None, false, 0, || 0)
            .unwrap();
        assert!(
            !reactor.latency_timer_fired(),
            "a pass was made again for a timer already woken"
        );
    }

    /// What the latency timeout the reactor holds was armed for.
    fn armed_latency_timeout(reactor: &Reactor) -> Option<Duration> {
        let held = reactor.latency_timer_src.take()?;
        let armed = match &*held.source_type() {
            SourceType::Timeout(ts, _) => Duration::from(ts),
            _ => unreachable!("the latency timer is a timeout"),
        };
        reactor.latency_timer_src.set(Some(held));
        Some(armed)
    }

    /// A pass arms the latency timeout for what remains until its deadline as
    /// it arms it, not for the remaining time it was handed, which was read
    /// before the drain.
    #[test]
    fn a_pass_arms_the_latency_timeout_for_what_remains_when_it_arms() {
        let reactor = bare_reactor();
        let due = Instant::now() + Duration::from_millis(1);
        reactor
            .wait(
                || Some(Duration::from_secs(60)),
                None,
                Some((due, Duration::from_secs(10))),
                false,
                0,
                || 0,
            )
            .unwrap();
        let armed = armed_latency_timeout(&reactor).expect("armed within the slice");
        assert!(
            armed <= Duration::from_millis(1),
            "armed for {armed:?} rather than what remained"
        );
    }

    /// A deadline the pass found further away than the preempt timer, on a
    /// time read before its drain, is armed when the pass then re-arms the
    /// preempt timer to fire after it.
    #[test]
    fn a_latency_deadline_inside_a_preempt_timer_rearmed_later_is_armed() {
        let reactor = bare_reactor();
        let slice = Duration::from_millis(50);
        let due = Instant::now() + Duration::from_millis(30);
        reactor
            .wait(
                || Some(slice),
                None,
                Some((due, Duration::from_millis(55))),
                false,
                0,
                || 0,
            )
            .unwrap();
        assert_eq!(
            held_latency_timer(&reactor).map(|(_, at)| at),
            Some(due),
            "a deadline inside the re-armed preempt timer was left unarmed"
        );
    }

    /// A latency timeout armed by a registration after the pass read the
    /// wheel, as by a waker the pass runs before it drains the rings, is kept
    /// though the deadline the pass read does not list it, unless that
    /// deadline is earlier. One armed before the pass began, whose timer is
    /// gone from the wheel, is given up.
    #[test]
    fn a_latency_timeout_armed_after_the_pass_read_the_wheel_is_kept() {
        let slice = Some(Duration::from_secs(60));
        let due = Instant::now() + Duration::from_secs(10);
        let sooner = due - Duration::from_secs(5);

        let reactor = bare_reactor();
        reactor.begin_pass();
        reactor.hasten_latency_timer(due).unwrap();
        reactor.wait(|| slice, None, None, false, 0, || 0).unwrap();
        assert_eq!(
            held_latency_timer(&reactor).map(|(_, at)| at),
            Some(due),
            "a timeout armed after the wheel was read was given up"
        );

        let reactor = bare_reactor();
        reactor.begin_pass();
        reactor.hasten_latency_timer(due).unwrap();
        reactor
            .wait(|| slice, None, until(sooner), false, 0, || 0)
            .unwrap();
        assert_eq!(
            held_latency_timer(&reactor).map(|(_, at)| at),
            Some(sooner),
            "a later timeout armed after the wheel was read displaced an earlier one"
        );

        let reactor = bare_reactor();
        reactor.hasten_latency_timer(due).unwrap();
        reactor.begin_pass();
        reactor.wait(|| slice, None, None, false, 0, || 0).unwrap();
        assert!(
            held_latency_timer(&reactor).is_none(),
            "a timeout for a timer gone from the wheel was kept"
        );
    }

    /// A latency timer registered while the pass holds the ring, after the
    /// pass drained a preempt timeout that fired, is deferred to another
    /// pass: the preempt timer it would otherwise wait for has fired already.
    #[test]
    fn a_latency_timer_is_deferred_past_a_preempt_timer_that_fired() {
        let reactor = bare_reactor();
        let slice = Duration::from_millis(1);
        let preempt = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Timeout(TimeoutSpec::from_duration(slice), 0),
            None,
            None,
        );
        preempt.inner.borrow_mut().wakers.result =
            Some(Err(io::Error::from_raw_os_error(libc::ETIME)));
        reactor.latency_preemption_timeout_src.set(Some(preempt));
        reactor.latency_preemption_armed_for.set(Some(slice));
        reactor
            .latency_preemption_fires_by
            .set(Some(Instant::now()));
        let ring = reactor.latency_ring.borrow_mut();
        reactor
            .hasten_latency_timer(Instant::now() + Duration::from_millis(5))
            .unwrap();
        drop(ring);
        assert!(
            reactor.take_deferred_latency_timer(),
            "trusted a preempt timer that had fired"
        );
    }

    /// A latency timer is armed at registration only when nothing would end
    /// the slice by its deadline: not when the timeout armed already comes
    /// first, and not when the preempt timer does.
    #[test]
    fn a_latency_timer_is_hastened_only_when_the_slice_would_outlast_it() {
        let reactor = bare_reactor();
        let now = Instant::now();
        let soon = now + Duration::from_millis(5);

        let preempt = |slice: Duration, fires: Instant| {
            reactor.latency_preemption_timeout_src.set(Some(Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Timeout(TimeoutSpec::from_duration(slice), 0),
                None,
                None,
            )));
            reactor.latency_preemption_armed_for.set(Some(slice));
            reactor.latency_preemption_fires_by.set(Some(fires));
        };
        preempt(Duration::from_millis(1), now + Duration::from_millis(1));
        reactor.hasten_latency_timer(soon).unwrap();
        assert!(
            held_latency_timer(&reactor).is_none(),
            "armed though the preempt timer ends the slice first"
        );

        preempt(Duration::from_millis(100), now + Duration::from_millis(100));
        reactor.hasten_latency_timer(soon).unwrap();
        let (armed, at) = held_latency_timer(&reactor).expect("the slice outlasts it");
        assert_eq!(at, soon);

        reactor
            .hasten_latency_timer(now + Duration::from_millis(50))
            .unwrap();
        let (kept, at) = held_latency_timer(&reactor).unwrap();
        assert!(
            std::ptr::eq(&*armed, &*kept) && at == soon,
            "an earlier timeout was replaced"
        );
    }

    /// The fast path this whole decision exists for: an unchanged preempt
    /// timer stays armed across waits both while lazy and after promotion to a
    /// kernel `IORING_OP_TIMEOUT`.
    #[test]
    fn an_unchanged_preempt_timer_stays_armed_across_waits() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        let wanted = Duration::from_millis(100);
        let lat_enters_before = reactor.latency_ring.borrow().enter_count;
        reactor
            .wait(|| Some(wanted), None, None, false, 0, || 0)
            .unwrap();
        let lazy_deadline = reactor
            .lazy_preempt_deadline
            .get()
            .expect("long slice arms lazily first");
        assert_eq!(
            reactor.latency_ring.borrow().enter_count,
            lat_enters_before,
            "lazy preempt arm must not enter latency_ring"
        );
        for _ in 0..3 {
            reactor
                .wait(|| Some(wanted), None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.lazy_preempt_deadline.get(), Some(lazy_deadline));
        }

        for _ in 0..Reactor::LAZY_PREEMPT_PROMOTE_CHECKS {
            assert!(!reactor.check_lazy_preempt());
        }
        assert!(reactor.lazy_preempt_deadline.get().is_none());
        let first = reactor.latency_preemption_timeout_src.take().unwrap();
        let armed = first.inner.clone();
        reactor.latency_preemption_timeout_src.set(Some(first));
        for _ in 0..3 {
            reactor
                .wait(|| Some(wanted), None, None, false, 0, || 0)
                .unwrap();
            let held = reactor.latency_preemption_timeout_src.take().unwrap();
            assert!(std::ptr::eq(&*armed, &*held.inner));
            reactor.latency_preemption_timeout_src.set(Some(held));
        }
    }

    /// A user timer left from a park that bailed out is not a preempt timer,
    /// whatever `wanted` is.
    #[test]
    fn a_user_timer_from_an_abandoned_park_is_given_up() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        reactor
            .wait(
                || None,
                Some(Duration::from_millis(20)),
                None,
                true,
                0,
                || 1,
            )
            .unwrap();
        let held = reactor.latency_preemption_timeout_src.take();
        assert!(held.is_some());
        reactor.latency_preemption_timeout_src.set(held);
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert!(reactor.latency_preemption_timeout_src.take().is_none());
    }

    /// Parks for `user` after `prepare`, returning how long the park lasted.
    fn park_after(
        prepare: impl FnOnce(&Reactor),
        wanted: Option<Duration>,
        user: Duration,
    ) -> Duration {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        prepare(&reactor);
        let start = Instant::now();
        reactor
            .wait(|| wanted, Some(user), None, true, 0, || 0)
            .unwrap();
        start.elapsed()
    }

    #[test]
    fn a_park_is_not_cut_short_by_an_abandoned_user_timer() {
        let parked = park_after(
            |reactor| {
                reactor
                    .wait(
                        || None,
                        Some(Duration::from_millis(20)),
                        None,
                        true,
                        0,
                        || 1,
                    )
                    .unwrap();
            },
            None,
            Duration::from_millis(300),
        );
        assert!(
            parked >= Duration::from_millis(250),
            "woke after {parked:?}"
        );
    }

    #[test]
    fn a_park_is_not_cut_short_by_a_kept_preempt_timer() {
        let preempt = Duration::from_millis(20);
        let parked = park_after(
            |reactor| {
                reactor
                    .wait(|| Some(preempt), None, None, false, 0, || 0)
                    .unwrap();
            },
            Some(preempt),
            Duration::from_millis(300),
        );
        assert!(
            parked >= Duration::from_millis(250),
            "woke after {parked:?}"
        );
    }

    fn eventfd_was_written(notifier: &sys::SleepNotifier) -> bool {
        let mut fd = libc::pollfd {
            fd: notifier.eventfd_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut fd, 1, 0) == 1 }
    }

    /// Guards against an owner that found work instead of sleeping leaving
    /// notification on, so the next ordinary wake wrote the eventfd for an
    /// owner that was awake.
    #[test]
    fn an_owner_that_finds_work_is_not_signalled_by_the_next_wake() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let events = notifier
            .sleep_unless_woken(|| 1, || unreachable!("there was work, so no sleep"))
            .unwrap();
        assert_eq!(events, 1);
        notifier.notify(false);
        assert!(!eventfd_was_written(&notifier));
    }

    /// Guards against a failed sleep leaving notification on, the same way.
    #[test]
    fn an_owner_whose_sleep_failed_is_not_signalled_by_the_next_wake() {
        let notifier = sys::new_sleep_notifier().unwrap();
        notifier
            .sleep_unless_woken(|| 0, || Err(io::Error::other("sleep failed")))
            .unwrap_err();
        notifier.notify(false);
        assert!(!eventfd_was_written(&notifier));
    }

    /// A timer the kernel did not take cannot end the sleep, so the reactor
    /// must not sleep on it. A transient `EBUSY` used to panic here.
    #[test]
    fn unsubmitted_sleep_timer_skips_the_sleep() {
        let (done, slept) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let notifier = sys::new_sleep_notifier().unwrap();
            let pool =
                BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
            let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
            reactor.install_eventfd();
            sys::test_support::fail_next_submit("latency", libc::EBUSY);
            let _ = done.send(reactor.wait(
                || None,
                Some(Duration::from_secs(60)),
                None,
                true,
                0,
                || 0,
            ));
        });
        let slept = slept
            .recv_timeout(Duration::from_secs(10))
            .expect("the reactor panicked, or slept without its timer");
        assert!(!slept.unwrap());
    }

    /// A read the kernel did not take stays in the ring and goes out with the
    /// next submit, so installing again must not queue a second read into the
    /// same buffer.
    #[test]
    fn an_eventfd_read_the_kernel_did_not_take_is_not_queued_twice() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        sys::test_support::fail_next_submit("latency", libc::EBUSY);
        let reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();
        assert!(
            sys::test_support::take_submit_failure("latency").is_none(),
            "the install did not submit"
        );
        let reads = || {
            let mut ring = reactor.latency_ring.borrow_mut();
            (ring.waiting_kernel_submission(), ring.in_kernel())
        };
        reactor.install_eventfd();
        assert_eq!(reads(), (1, 0), "(queued, in kernel)");
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert_eq!(reads(), (0, 1), "(queued, in kernel)");
        assert!(reactor.eventfd_src.is_installed().unwrap());
    }

    /// Every input the decision can be given, and the property that has to
    /// hold for all of them: a `wait` never ends wanting preemption with the
    /// wrong thing armed, or nothing.
    ///
    /// Nine cases, so this is the whole function rather than a sample of it.
    #[test]
    fn every_preempt_observation_leaves_the_right_thing_armed() {
        const A: Duration = Duration::from_millis(1);
        const B: Duration = Duration::from_millis(100);
        let durations = [None, Some(A), Some(B)];

        let mut table = Vec::new();
        for armed_for in durations {
            for wanted in durations {
                let observation = PreemptObservation { armed_for, wanted };
                let action = observation.decide();
                let held = match action {
                    PreemptAction::Leave => armed_for,
                    PreemptAction::Rearm(duration) => Some(duration),
                };
                if let Some(wanted) = wanted {
                    assert_eq!(
                        held,
                        Some(wanted),
                        "{observation:?} finished with the wrong timer armed"
                    );
                }
                table.push(format!("{armed_for:?} {wanted:?} {action:?}"));
            }
        }

        assert_eq!(
            table,
            [
                "None None Leave",
                "None Some(1ms) Rearm(1ms)",
                "None Some(100ms) Rearm(100ms)",
                "Some(1ms) None Leave",
                "Some(1ms) Some(1ms) Leave",
                "Some(1ms) Some(100ms) Rearm(100ms)",
                "Some(100ms) None Leave",
                "Some(100ms) Some(1ms) Rearm(1ms)",
                "Some(100ms) Some(100ms) Leave",
            ]
        );
    }

    /// The table is only worth having if a wrong decision fails it, so here is
    /// one: the mistake this had twice, treating a timer that is not there as
    /// good enough to keep.
    #[test]
    fn the_property_rejects_a_decision_that_keeps_nothing() {
        fn keeps_nothing(_: PreemptObservation) -> PreemptAction {
            PreemptAction::Leave
        }

        const A: Duration = Duration::from_millis(1);
        let observation = PreemptObservation {
            armed_for: None,
            wanted: Some(A),
        };
        let held = match keeps_nothing(observation) {
            PreemptAction::Leave => observation.armed_for,
            PreemptAction::Rearm(duration) => Some(duration),
        };
        assert_ne!(
            held, observation.wanted,
            "the property passed a decision that arms nothing at all"
        );
    }

    #[test]
    fn arena_does_not_expose_freed_memory() {
        const BUDDY_FREE_LIST_LINKS: usize = 2 * std::mem::size_of::<usize>();
        let layout = Layout::from_size_align(65536, 4096).unwrap();
        unsafe {
            let dirty = alloc::alloc::alloc(layout);
            dirty.write_bytes(0xab, layout.size());
            alloc::alloc::dealloc(dirty, layout);
        }
        let allocator = Rc::new(UringBufferAllocator::new(layout.size()));
        let buf = allocator.new_buffer(4096).unwrap();
        assert!(allocator.as_bytes().as_ptr_range().contains(&buf.as_ptr()));
        assert!(buf.as_bytes()[BUDDY_FREE_LIST_LINKS..]
            .iter()
            .all(|&b| b == 0));
    }

    #[test]
    fn allocator() {
        let l = Layout::from_size_align(10 << 20, 4 << 10).unwrap();
        let (data, mut allocator) = unsafe {
            let data = alloc::alloc::alloc(l);
            assert_eq!(data as usize & 4095, 0);
            let data = std::ptr::NonNull::new(data).unwrap();
            (
                data,
                BuddyAlloc::new(BuddyAllocParam::new(data.as_ptr(), l.size(), l.align())),
            )
        };
        let x = allocator.malloc(4096);
        assert_eq!(x as usize & 4095, 0);
        let x = allocator.malloc(1024);
        assert_eq!(x as usize & 4095, 0);
        let x = allocator.malloc(1);
        assert_eq!(x as usize & 4095, 0);
        unsafe { alloc::alloc::dealloc(data.as_ptr(), l) }
    }

    /// A buffer keeps its fixed index in the pool that made it, so writes from
    /// this reactor's own pool still take the fixed-buffer opcode, and loses
    /// it in any other pool, even one registered under the same index.
    #[test]
    fn a_buffer_is_registered_only_in_its_own_pool() {
        let own = Rc::new(UringBufferAllocator::new(65536));
        let other = Rc::new(UringBufferAllocator::new(65536));
        own.activate_registered_buffers(0);
        other.activate_registered_buffers(0);
        let buf = own.new_buffer(4096).unwrap();
        assert_eq!(buf.registered_index_in(&own), Some(0));
        assert_eq!(buf.registered_index_in(&other), None);
    }

    /// The allocator fails with a single page, because it needs extra metadata
    /// space
    #[test]
    fn allocator_exhaustion() {
        let al = Rc::new(UringBufferAllocator::new(8192));
        al.activate_registered_buffers(1234);
        let x = al.new_buffer(4096).unwrap();
        let y = al.new_buffer(4096).unwrap();

        if y.uring_buffer_id().is_some() {
            panic!("Expected non-uring buffer")
        }

        if y.uring_buffer_id().is_some() {
            unreachable!("Expected non-uring buffer")
        }
        drop(x);
        drop(y);

        let x = al.new_buffer(4096).unwrap();
        match x.uring_buffer_id() {
            Some(x) => assert_eq!(x, 1234),
            None => unreachable!("Expected uring buffer"),
        }
        drop(x);
        let x = al.new_buffer(40960).unwrap();
        if x.uring_buffer_id().is_some() {
            unreachable!("Expected non-uring buffer")
        }
    }

    /// A close still queued on any of the three rings is made when the
    /// reactor drops.
    #[test]
    fn dropped_reactor_closes_queued_descriptors_on_every_ring() {
        let dir = crate::test_utils::make_tmp_test_directory(
            "dropped_reactor_closes_queued_descriptors_on_every_ring",
        );
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let mut reactor = Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::none()).unwrap();

        let queues = [
            ("main", reactor.main_ring.get_mut().submission_queue()),
            ("latency", reactor.latency_ring.get_mut().submission_queue()),
            ("poll", reactor.poll_ring.get_mut().submission_queue()),
        ];
        let paths: Vec<_> = queues
            .into_iter()
            .map(|(ring, queue)| {
                let path = dir.path.join(ring);
                let fd = std::os::fd::IntoRawFd::into_raw_fd(std::fs::File::create(&path).unwrap());
                queue.borrow_mut().submissions.push_back(UringDescriptor {
                    args: UringOpDescriptor::Close,
                    fd,
                    flags: squeue::Flags::empty(),
                    user_data: 0,
                });
                std::fs::canonicalize(path).unwrap()
            })
            .collect();
        drop(reactor);

        let open: Vec<_> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|f| std::fs::canonicalize(f.unwrap().path()).ok())
            .filter(|f| paths.contains(f))
            .collect();
        assert!(open.is_empty(), "still open: {open:?}");
    }

    /// Enqueues three nops. The second is soft-linked to the third.
    #[test]
    fn sqe_link_chain() {
        let allocator = Rc::new(UringBufferAllocator::new(65536));
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        let mut ring =
            SleepableRing::new(4, "main", allocator, source_map, SleepableRingKind::Main).unwrap();
        let q = ring.submission_queue();
        let mut queue = q.borrow_mut();

        for i in 0..3 {
            queue.submissions.push_back(UringDescriptor {
                args: UringOpDescriptor::Nop,
                fd: -1,
                flags: if i == 1 {
                    squeue::Flags::IO_LINK
                } else {
                    squeue::Flags::empty()
                },
                user_data: 0,
            });
        }

        ring.submit_one_event(&mut queue.submissions);
        assert_eq!(1, ring.submit_sqes().unwrap());
        assert_eq!(1, ring.consume_completion_queue(&mut 0));

        ring.submit_one_event(&mut queue.submissions);
        assert_eq!(2, ring.submit_sqes().unwrap());
        assert_eq!(2, ring.consume_completion_queue(&mut 0));
    }

    fn ring_with_map() -> (SleepableRing, Rc<RefCell<SourceMap>>) {
        let allocator = Rc::new(UringBufferAllocator::new(65536));
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        let ring = SleepableRing::new(
            4,
            "main",
            allocator,
            source_map.clone(),
            SleepableRingKind::Main,
        )
        .unwrap();
        (ring, source_map)
    }

    fn timed_nop(ring: &mut SleepableRing, source_map: &RefCell<SourceMap>) -> Source {
        let source = Source::new(
            IoRequirements::default(),
            -1,
            SourceType::Invalid,
            None,
            None,
        );
        source.set_timeout(Duration::from_secs(60));
        queue_request_into_ring(
            ring,
            &source,
            UringOpDescriptor::Nop,
            &mut source_map.borrow_mut(),
        );
        source
    }

    /// The link timeout is queued right behind its operation and retires both
    /// the source and its `SourceMap` link-timeout slot cleanly.
    #[test]
    fn timed_source_submits_with_its_link_timeout() {
        let (mut ring, source_map) = ring_with_map();
        let _source = timed_nop(&mut ring, &source_map);
        assert_eq!(source_map.borrow().occupied(), 1);
        assert_eq!(source_map.borrow().link_timeout_occupied(), 1);

        let q = ring.submission_queue();
        assert_eq!(
            Some(true),
            ring.submit_one_event(&mut q.borrow_mut().submissions)
        );
        assert_eq!(2, ring.submit_sqes().unwrap());
        let mut completed = ring.consume_completion_queue(&mut 0);
        while ring.in_kernel() > 0 {
            let _ = ring.ring.submit_and_wait(1);
            completed += ring.consume_completion_queue(&mut 0);
        }
        assert_eq!(2, completed);
        assert_eq!(ring.in_kernel(), 0);
        assert_eq!(source_map.borrow().occupied(), 0);
        assert_eq!(source_map.borrow().link_timeout_occupied(), 0);
    }

    /// A cancelled source takes its trailing link timeout along before it
    /// reaches the ring and releases its `SourceMap` link-timeout slot.
    #[test]
    fn dropped_timed_source_takes_its_link_timeout_along() {
        let (mut ring, source_map) = ring_with_map();
        drop(timed_nop(&mut ring, &source_map));

        let q = ring.submission_queue();
        assert_eq!(
            Some(false),
            ring.submit_one_event(&mut q.borrow_mut().submissions)
        );
        assert_eq!(0, ring.submit_sqes().unwrap());
        assert_eq!(source_map.borrow().occupied(), 0);
        assert_eq!(source_map.borrow().link_timeout_occupied(), 0);
    }

    /// Returns the `(st_dev, st_ino)` identity of an open file descriptor, or
    /// `None` if `fd` is closed. Comparing identities instead of bare openness
    /// stays deterministic even when parallel tests reuse a closed FD number.
    fn fd_identity(fd: RawFd) -> Option<(libc::dev_t, libc::ino_t)> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0 {
            let stat = unsafe { stat.assume_init() };
            Some((stat.st_dev, stat.st_ino))
        } else {
            None
        }
    }

    /// Dropping an unsubmitted (`Enqueued`) owned connect source closes its
    /// descriptor immediately and drops any trailing `LinkTimeout` before it
    /// reaches the ring.
    #[test]
    fn dropped_enqueued_connect_closes_fd_and_drops_link_timeout() {
        use std::os::fd::AsRawFd;

        let (mut ring, source_map) = ring_with_map();
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let raw_fd = socket.as_raw_fd();
        let orig_id = fd_identity(raw_fd).expect("fresh socket must be open");
        let addr = nix::sys::socket::SockaddrStorage::from(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            1,
        )));
        let source = Source::new(
            IoRequirements::default(),
            raw_fd,
            SourceType::Connect(
                Some(OwnedFd::from(socket)),
                crate::sys::source::ConnectAddr::new(addr),
            ),
            None,
            None,
        );
        source.set_timeout(Duration::from_secs(60));
        queue_request_into_ring(
            &mut ring,
            &source,
            UringOpDescriptor::Connect,
            &mut source_map.borrow_mut(),
        );
        assert_eq!(fd_identity(raw_fd), Some(orig_id));

        drop(source);
        assert_ne!(
            fd_identity(raw_fd),
            Some(orig_id),
            "enqueued connect fd should close immediately on drop"
        );

        let q = ring.submission_queue();
        assert_eq!(
            Some(false),
            ring.submit_one_event(&mut q.borrow_mut().submissions)
        );
        assert_eq!(0, ring.submit_sqes().unwrap());
        assert_eq!(source_map.borrow().occupied(), 0);
        assert_eq!(source_map.borrow().link_timeout_occupied(), 0);
    }

    /// Dropping a `Dispatched` owned connect source keeps the descriptor open
    /// until the kernel retires its CQE, and closes it on retirement even if
    /// the connect completed successfully before cancellation arrived.
    #[test]
    fn dropped_dispatched_connect_retains_fd_until_cqe_retirement() {
        use std::os::fd::AsRawFd;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut ring, source_map) = ring_with_map();
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let raw_fd = socket.as_raw_fd();
        let orig_id = fd_identity(raw_fd).expect("fresh socket must be open");
        let storage = nix::sys::socket::SockaddrStorage::from(addr);
        let source = Source::new(
            IoRequirements::default(),
            raw_fd,
            SourceType::Connect(
                Some(OwnedFd::from(socket)),
                crate::sys::source::ConnectAddr::new(storage),
            ),
            None,
            None,
        );
        queue_request_into_ring(
            &mut ring,
            &source,
            UringOpDescriptor::Connect,
            &mut source_map.borrow_mut(),
        );

        let q = ring.submission_queue();
        assert_eq!(
            Some(true),
            ring.submit_one_event(&mut q.borrow_mut().submissions)
        );
        assert_eq!(1, ring.submit_sqes().unwrap());

        drop(source);
        assert_eq!(
            fd_identity(raw_fd),
            Some(orig_id),
            "dispatched connect fd must stay open until its CQE is reaped"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while ring.in_kernel() > 0 {
            assert!(
                Instant::now() < deadline,
                "connect and cancel CQEs did not retire in time"
            );
            ring.flush_cancellations(&mut 0);
            let _ = ring.consume_submission_queue();
            if ring.in_kernel() > 0 {
                let _ = ring.ring.submit_and_wait(1);
                ring.consume_completion_queue(&mut 0);
            }
        }
        assert_ne!(
            fd_identity(raw_fd),
            Some(orig_id),
            "abandoned connect fd must close once its CQE retires"
        );
    }

    /// Without its timer, the eventfd write would run at once and preempt.
    #[test]
    fn dropped_throughput_timer_takes_its_eventfd_write_along() {
        use nix::sys::eventfd::{EfdFlags, EventFd};
        use std::os::fd::AsRawFd;

        let (mut ring, _source_map) = ring_with_map();
        let eventfd = EventFd::from_flags(EfdFlags::EFD_NONBLOCK).unwrap();
        drop(ring.prepare_throughput_preemption_timer(1, eventfd.as_raw_fd()));

        let q = ring.submission_queue();
        assert_eq!(
            Some(false),
            ring.submit_one_event(&mut q.borrow_mut().submissions)
        );
        assert_eq!(0, ring.submit_sqes().unwrap());
        assert_eq!(Err(nix::errno::Errno::EAGAIN), eventfd.read());
    }

    #[test]
    #[should_panic(expected = "Unterminated SQE link chain")]
    /// If the link chain points outside of the queue, we panic
    fn unterminated_sqe_link_chain() {
        let allocator = Rc::new(UringBufferAllocator::new(65536));
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        let mut ring =
            SleepableRing::new(2, "main", allocator, source_map, SleepableRingKind::Main).unwrap();
        let q = ring.submission_queue();
        let mut queue = q.borrow_mut();

        queue.submissions.push_back(UringDescriptor {
            args: UringOpDescriptor::Close,
            fd: -1,
            flags: squeue::Flags::IO_LINK,
            user_data: 0,
        });

        ring.submit_one_event(&mut queue.submissions);
    }

    /// The buffer's pages are never written; the kernel reads as many as the
    /// socket's send buffer takes, which maps the zero page.
    #[test]
    fn a_send_longer_than_the_kernel_moves_at_once_is_short_not_empty() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex.run(async {
            let (writer, _reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            let buf = DmaBuffer::new(1 << 32).unwrap();
            let source = crate::executor()
                .reactor()
                .rushed_send(writer.as_raw_fd(), buf, None)
                .unwrap();
            let sent = source.collect_rw().await.unwrap();
            assert!(sent > 0 && sent <= MAX_RW_COUNT, "sent {sent}");
        });
    }

    /// Only the first page of the receiving buffer is ever written.
    #[test]
    fn a_receive_into_a_buffer_of_four_gib_is_not_an_empty_read() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex.run(async {
            let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
            use std::os::fd::AsRawFd as _;
            std::io::Write::write_all(&mut writer, b"hello").unwrap();
            let buffer = crate::net::OwnedRxBuf::new(vec![0; 1 << 32]);
            let source = crate::executor()
                .reactor()
                .recv_into(reader.as_raw_fd(), buffer);
            assert_eq!(source.collect_rw().await.unwrap(), 5);
            match source.extract_source_type() {
                SourceType::SockRecvInto(Some(buffer)) => {
                    assert_eq!(&buffer.as_bytes()[..5], b"hello")
                }
                _ => unreachable!(),
            }
        });
    }

    #[test]
    #[should_panic(expected = "Unterminated SQE link chain or submission queue overflow")]
    /// If the link chain is longer than the io_uring submission queue, we panic
    fn sqe_link_chain_overflow() {
        let allocator = Rc::new(UringBufferAllocator::new(65536));
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        let mut ring =
            SleepableRing::new(2, "main", allocator, source_map, SleepableRingKind::Main).unwrap();
        let q = ring.submission_queue();
        let mut queue = q.borrow_mut();

        for _ in 0..2 {
            queue.submissions.push_back(UringDescriptor {
                args: UringOpDescriptor::Close,
                fd: -1,
                flags: squeue::Flags::IO_LINK,
                user_data: 0,
            });
        }

        queue.submissions.push_back(UringDescriptor {
            args: UringOpDescriptor::Close,
            fd: -1,
            flags: squeue::Flags::empty(),
            user_data: 0,
        });

        ring.submit_one_event(&mut queue.submissions);
    }

    /// Sets this process's soft memlock limit, leaving the hard limit alone.
    fn set_soft_memlock_limit(soft: u64) {
        let (_, hard) = Resource::MEMLOCK.get().unwrap();
        assert!(
            soft <= hard,
            "the hard memlock limit {hard} is below {soft}"
        );
        Resource::MEMLOCK.set(soft, hard).unwrap();
    }

    /// Builds an executor and runs a task on it, so a build that returns is
    /// known to work.
    fn build_and_run_an_executor() -> crate::Result<(), ()> {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound).make()?;
        assert_eq!(ex.run(async { crate::spawn_local(async { 7 }).await }), 7);
        Ok(())
    }

    /// Asserts the build failed on a memlock limit of 64 KiB, and said so.
    fn assert_memlock_limit_reported(built: crate::Result<(), ()>) {
        match built {
            Err(GlommioError::ReactorError(ReactorErrorKind::MemLockLimit(limit, min))) => {
                assert_eq!((limit, min), (64 * 1024, 512 * 1024));
            }
            other => panic!("expected MemLockLimit, got {other:?}"),
        }
    }

    rusty_fork_test! {
        /// 64 KiB is a common default soft limit. Kernels from 5.12 charge
        /// the rings to the memory cgroup, so nothing stops an executor
        /// there. Forked, since the limit is per process.
        #[test]
        fn an_executor_starts_under_a_64_kib_memlock_limit() {
            set_soft_memlock_limit(64 * 1024);
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            let echoed = ex.run(async {
                let (mut a, mut b) = crate::net::UnixStream::pair().unwrap();
                a.write_all(b"ping").await.unwrap();
                let mut buf = [0u8; 4];
                b.read_exact(&mut buf).await.unwrap();
                buf
            });
            assert_eq!(&echoed, b"ping");
        }

        /// A kernel before 5.12 refuses a ring with a bare `ENOMEM` once the
        /// memlock limit is spent. Under a low limit the caller is told
        /// which limit, whichever ring was refused.
        #[test]
        fn a_ring_refused_for_memory_under_a_low_memlock_limit_reports_the_limit() {
            build_and_run_an_executor().unwrap();
            set_soft_memlock_limit(64 * 1024);
            sys::test_support::fail_next_ring_setup(libc::ENOMEM);
            assert_memlock_limit_reported(build_and_run_an_executor());
        }

        /// The support probe builds the first ring of the process, so on
        /// such a kernel it is the one refused when the limit is near zero.
        #[test]
        fn a_probe_refused_for_memory_under_a_low_memlock_limit_reports_the_limit() {
            set_soft_memlock_limit(64 * 1024);
            sys::test_support::fail_next_ring_setup(libc::ENOMEM);
            assert_memlock_limit_reported(build_and_run_an_executor());
        }

        /// From 512 KiB up the limit is not what ran out, and the `ENOMEM`
        /// is reported as it came.
        #[test]
        fn a_ring_refused_for_memory_at_512_kib_of_memlock_stays_an_io_error() {
            build_and_run_an_executor().unwrap();
            set_soft_memlock_limit(512 * 1024);
            sys::test_support::fail_next_ring_setup(libc::ENOMEM);
            match build_and_run_an_executor() {
                Err(GlommioError::IoError(err)) => {
                    assert_eq!(err.raw_os_error(), Some(libc::ENOMEM), "{err}");
                }
                other => panic!("expected the ENOMEM, got {other:?}"),
            }
        }
    }

    /// Leaves the process unable to start a thread, so the kernel cannot
    /// create the io-wq worker a punted request needs. Root is exempt from
    /// `RLIMIT_NPROC`, and CI runs the tests as root, so a root process
    /// first becomes `nobody`.
    fn forbid_new_threads() {
        let (_, hard) = Resource::NPROC.get().unwrap();
        Resource::NPROC.set(0, hard).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            let nobody = 65534;
            assert_eq!(unsafe { libc::setresgid(nobody, nobody, nobody) }, 0);
            assert_eq!(unsafe { libc::setresuid(nobody, nobody, nobody) }, 0);
        }
    }

    rusty_fork_test! {
        /// A request the kernel cancels for want of an io-wq worker has no
        /// linked timeout, so it reports the kernel's `ECANCELED`, not a
        /// timeout. Opening with `O_CREAT` is always punted to io-wq. Forked,
        /// since the thread limit and the user are per process. Kernels before
        /// 5.15 may not cancel such work, and the test expects one that does.
        #[test]
        fn a_request_the_kernel_cancels_without_a_timeout_reports_ecanceled() {
            let path = std::env::temp_dir().join(format!(
                "glommio-ecanceled-{}",
                std::process::id()
            ));
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            let created = ex.run(async move {
                forbid_new_threads();
                crate::io::DmaFile::create(&path).await.map(|_| ())
            });
            let err = created.expect_err("created a file with no io-wq worker");
            assert_eq!(err.raw_os_error(), Some(libc::ECANCELED), "{err}");
            assert_ne!(io::Error::from(err).kind(), io::ErrorKind::TimedOut);
        }
    }

    rusty_fork_test! {
        /// A waker that polls its receive on the spot, inside the reactor's
        /// pass, reads the datagram that completed it. Forked, since a waker
        /// woken under the source's borrow aborted the process.
        #[test]
        fn a_recv_polled_inside_its_wake_reads_the_datagram() {
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .make()
                .unwrap();
            ex.run(async {
                let receiver = Rc::new(crate::net::UdpSocket::bind("127.0.0.1:0").unwrap());
                let sender = crate::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let got = Rc::new(std::cell::Cell::new(None));
                crate::test_utils::poll_on_wake(crate::enclose! { (receiver, got) async move {
                    let mut buf = [0u8; 8];
                    got.set(Some(receiver.recv_from(&mut buf).await.unwrap().0));
                }});
                assert_eq!(got.get(), None);

                sender
                    .send_to(b"ping", receiver.local_addr().unwrap())
                    .await
                    .unwrap();
                let start = Instant::now();
                while got.get().is_none() {
                    assert!(start.elapsed() < Duration::from_secs(10), "never received");
                    crate::timer::sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(got.get(), Some(4));
            });
        }

        /// The same for a multishot receive, woken by an arrival that leaves
        /// the request armed. The future drops the armed source when it
        /// has what it wanted, from inside the wake.
        #[test]
        fn a_multishot_receive_polled_inside_its_wake_reads_the_arrival() {
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(crate::RecvBuffers::exact(8, 64))
                .make()
                .unwrap();
            ex.run(async {
                let (mut writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
                use std::os::fd::AsRawFd as _;
                let reactor = crate::executor().reactor();
                let source = reactor.recv_multi(reader.as_raw_fd(), usize::MAX).unwrap();
                settle(&reactor);
                let seen = Rc::new(std::cell::Cell::new(false));
                crate::test_utils::poll_on_wake(crate::enclose! { (seen) async move {
                    std::future::poll_fn(|cx| {
                        let (ready, armed) = arrivals(&source);
                        if ready.concat() == b"one" {
                            assert!(armed, "woken by the arrival, not by the end");
                            std::task::Poll::Ready(())
                        } else {
                            source.add_waiter_single(cx.waker());
                            std::task::Poll::Pending
                        }
                    })
                    .await;
                    seen.set(true);
                }});
                assert!(!seen.get());

                std::io::Write::write_all(&mut writer, b"one").unwrap();
                settle(&reactor);
                assert!(seen.get(), "the arrival was never read");
                settle(&reactor);
            });
        }
    }

    /// Verifies that `build_ring_with_fallbacks` advances along the fallback
    /// cascade strictly on `EINVAL` and propagates `ENOMEM`, `EMFILE`, and
    /// `EPERM` immediately without masking them behind later fallbacks.
    #[test]
    fn ring_setup_fallback_retries_only_on_einval() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALLS: AtomicUsize = AtomicUsize::new(0);

        CALLS.store(0, Ordering::SeqCst);
        let res = build_ring_with_fallbacks(
            8,
            &[
                |_| {
                    CALLS.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                },
                |_| {
                    CALLS.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                },
                |entries| {
                    CALLS.fetch_add(1, Ordering::SeqCst);
                    Ok(entries)
                },
            ],
        );
        assert_eq!(res.unwrap(), 8);
        assert_eq!(CALLS.load(Ordering::SeqCst), 3);

        for errno in [libc::ENOMEM, libc::EMFILE, libc::EPERM] {
            static NON_EINVAL_ERRNO: std::sync::atomic::AtomicI32 =
                std::sync::atomic::AtomicI32::new(0);
            NON_EINVAL_ERRNO.store(errno, Ordering::SeqCst);
            CALLS.store(0, Ordering::SeqCst);
            let err = build_ring_with_fallbacks(
                8,
                &[
                    |_| {
                        CALLS.fetch_add(1, Ordering::SeqCst);
                        Err(io::Error::from_raw_os_error(
                            NON_EINVAL_ERRNO.load(Ordering::SeqCst),
                        ))
                    },
                    |entries| {
                        CALLS.fetch_add(1, Ordering::SeqCst);
                        Ok(entries)
                    },
                ],
            )
            .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(errno));
            assert_eq!(
                CALLS.load(Ordering::SeqCst),
                1,
                "fallback must not run after non-EINVAL errno {errno}"
            );
        }
    }

    /// Verifies each of the four reactor rings selects only sound flags:
    /// `latency_ring` and `main_ring` never enable `DEFER_TASKRUN` or
    /// `COOP_TASKRUN` / `taskrun_flag` (preserving completion-driven
    /// mid-slice preemption while tasks run in userspace), and `socket_ring`
    /// never enables `taskrun_flag` alongside `cooperative`.
    #[test]
    fn reactor_ring_flags_match_soundness_matrix() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let reactor =
            Reactor::new(notifier, 0, 128, pool, crate::RecvBuffers::exact(16, 4096)).unwrap();

        let main = reactor.main_ring.borrow();
        let lat = reactor.latency_ring.borrow();
        let poll = reactor.poll_ring.borrow();
        let sock = reactor.socket_ring().unwrap().borrow();

        assert!(
            !lat.cooperative && !lat.taskrun_flag,
            "latency_ring must never enable DEFER_TASKRUN or COOP_TASKRUN"
        );
        assert!(
            !main.cooperative && !main.taskrun_flag,
            "main_ring must never enable DEFER_TASKRUN or COOP_TASKRUN"
        );
        assert!(
            !(sock.cooperative && sock.taskrun_flag),
            "socket_ring must never inspect IORING_SQ_TASKRUN when DEFER_TASKRUN is active"
        );
        assert!(poll.ring.params().is_setup_iopoll());
        assert!(!main.ring.params().is_setup_sqpoll());
        assert!(!lat.ring.params().is_setup_sqpoll());
        assert!(!sock.ring.params().is_setup_sqpoll());

        if lat.ring.params().is_setup_single_issuer() {
            assert!(main.ring.params().is_setup_single_issuer());
            assert!(!main.taskrun_flag);
            assert!(poll.ring.params().is_setup_single_issuer());
            assert!(sock.ring.params().is_setup_single_issuer());
        }
    }

    /// Stage 2 probe #2: with `socket_ring` (`DEFER_TASKRUN`) active as the
    /// sleeping ring, verifies that sleeping in `socket_ring` wakes promptly
    /// for (a) a delayed `main_ring` (`SINGLE_ISSUER`) pipe read,
    /// (b) a delayed foreign `Waker` delivered via `latency_ring`'s `eventfd`
    /// (with a negative control verifying that setting `ready` without calling
    /// `wake()` genuinely times out instead of being masked by re-polling),
    /// and (c) a delayed `user_timer` armed on `latency_ring`.
    #[test]
    fn socket_ring_sleep_wakes_on_main_ring_and_latency_ring_events() {
        use std::{
            future::Future,
            os::fd::AsRawFd,
            pin::Pin,
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc, Mutex,
            },
            task::{Context, Poll, Waker},
        };

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(16, 4096))
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            assert!(
                reactor.sys.socket_ring().is_some(),
                "probe requires an active socket_ring"
            );

            let (pipe_r, pipe_w) = nix::unistd::pipe().unwrap();
            let writer_thread = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                let mut f = std::fs::File::from(pipe_w);
                std::io::Write::write_all(&mut f, b"pipe").unwrap();
            });
            let read_src = reactor.read_buffered(pipe_r.as_raw_fd(), u64::MAX, 4, None);
            let n = crate::timer::timeout(Duration::from_secs(5), async {
                read_src.collect_rw().await.map_err(Into::into)
            })
            .await
            .expect("socket_ring sleep deadlocked waiting on main_ring pipe read");
            assert_eq!(n, 4);
            writer_thread.join().unwrap();
            drop(pipe_r);

            struct ForeignWait {
                ready: Arc<AtomicBool>,
                slot: Arc<Mutex<Option<Waker>>>,
            }
            impl Future for ForeignWait {
                type Output = ();
                fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                    if self.ready.load(Ordering::Acquire) {
                        Poll::Ready(())
                    } else {
                        *self.slot.lock().unwrap() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                }
            }

            let neg_ready = Arc::new(AtomicBool::new(false));
            let neg_waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let neg_task = crate::spawn_local(ForeignWait {
                ready: neg_ready.clone(),
                slot: neg_waker.clone(),
            });
            futures_lite::future::yield_now().await;
            let _held_waker = neg_waker
                .lock()
                .unwrap()
                .take()
                .expect("negative-control ForeignWait must park before flipping ready");
            neg_ready.store(true, Ordering::Release);
            let neg_res = crate::timer::timeout(Duration::from_millis(30), async {
                neg_task.await;
                Ok(())
            })
            .await;
            assert!(
                matches!(neg_res, Err(crate::GlommioError::TimedOut(_))),
                "lost foreign notification must time out instead of being masked by watchdog re-poll"
            );

            let ready = Arc::new(AtomicBool::new(false));
            let stored_waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let wait_task = crate::spawn_local(ForeignWait {
                ready: ready.clone(),
                slot: stored_waker.clone(),
            });
            let waker_thread = {
                let ready = ready.clone();
                let stored_waker = stored_waker.clone();
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let w = loop {
                        if let Some(w) = stored_waker.lock().unwrap().take() {
                            break w;
                        }
                        assert!(Instant::now() < deadline, "waiter never parked");
                        std::thread::sleep(Duration::from_millis(1));
                    };
                    std::thread::sleep(Duration::from_millis(15));
                    ready.store(true, Ordering::Release);
                    w.wake();
                })
            };
            crate::timer::timeout(Duration::from_secs(5), async {
                wait_task.await;
                Ok(())
            })
            .await
            .expect("socket_ring sleep missed foreign eventfd wake on latency_ring");
            waker_thread.join().unwrap();

            let timer_start = Instant::now();
            crate::timer::timeout(Duration::from_secs(5), async {
                crate::timer::Timer::new(Duration::from_millis(15)).await;
                Ok(())
            })
            .await
            .expect("socket_ring sleep missed user_timer on latency_ring");
            assert!(timer_start.elapsed() >= Duration::from_millis(15));
        });
    }

    /// Stage 2 probe #3: explicitly constructs a `COOP_TASKRUN | TASKRUN_FLAG`
    /// `SleepableRing` (exercising the `socket_ring` fallback path even when
    /// `DEFER_TASKRUN` is supported) and verifies zero idle syscalls plus
    /// `has_pending_taskrun`, `needs_kernel_enter`, `can_sleep`,
    /// `flush_pending_taskrun`, and `poll` reaping delayed pipe completions.
    #[test]
    fn coop_taskrun_sleepable_ring_reaps_via_taskrun_flag_without_idle_syscalls() {
        use std::os::fd::AsRawFd;

        let allocator = Rc::new(UringBufferAllocator::new(65536));
        let source_map = Rc::new(RefCell::new(SourceMap::default()));
        let Some(mut ring) =
            SleepableRing::new_coop_taskrun_for_test(8, "coop-test", allocator, source_map.clone())
                .unwrap()
        else {
            return;
        };
        assert!(ring.taskrun_flag && !ring.cooperative);

        let (pipe_r, pipe_w) = nix::unistd::pipe().unwrap();
        let read_src = Source::new(
            IoRequirements::default(),
            pipe_r.as_raw_fd(),
            SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), None),
            None,
            None,
        );
        read_src.add_waiter_single(std::task::Waker::noop());
        queue_request_into_ring(
            &mut ring,
            &read_src,
            UringOpDescriptor::Read(u64::MAX, 4),
            &mut source_map.borrow_mut(),
        );
        let mut woke = 0;
        ring.poll(&mut woke).unwrap();
        assert!(read_src.result().is_none());

        let enters_idle = ring.enter_count;
        for _ in 0..8 {
            assert!(!ring.has_pending_taskrun());
            assert!(!ring.needs_kernel_enter());
            assert!(ring.can_sleep());
            ring.flush_pending_taskrun().unwrap();
            ring.poll(&mut woke).unwrap();
        }
        assert_eq!(
            ring.enter_count, enters_idle,
            "idle COOP_TASKRUN ring must make zero io_uring_enter syscalls"
        );

        let writer1 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            let mut f = std::fs::File::from(pipe_w);
            std::io::Write::write_all(&mut f, b"flsh").unwrap();
            f
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_taskrun = false;
        while Instant::now() < deadline {
            if ring.has_pending_taskrun() {
                saw_taskrun = true;
                assert!(
                    ring.needs_kernel_enter(),
                    "has_pending_taskrun must imply needs_kernel_enter"
                );
                assert!(
                    !ring.can_sleep(),
                    "has_pending_taskrun must prevent sleeping"
                );
                ring.flush_pending_taskrun().unwrap();
                ring.consume_completion_queue(&mut woke);
                break;
            }
            if ring.waiting_kernel_collection() > 0 {
                ring.consume_completion_queue(&mut woke);
                break;
            }
            std::hint::spin_loop();
        }
        let pipe_w = writer1.join().unwrap();
        assert_eq!(
            read_src
                .result()
                .expect("flush_pending_taskrun failed to reap COOP_TASKRUN completion")
                .unwrap(),
            4
        );
        if saw_taskrun {
            assert!(
                ring.enter_count > enters_idle,
                "flush_pending_taskrun must enter the kernel when IORING_SQ_TASKRUN is set"
            );
        }

        let read_src2 = Source::new(
            IoRequirements::default(),
            pipe_r.as_raw_fd(),
            SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), None),
            None,
            None,
        );
        read_src2.add_waiter_single(std::task::Waker::noop());
        queue_request_into_ring(
            &mut ring,
            &read_src2,
            UringOpDescriptor::Read(u64::MAX, 4),
            &mut source_map.borrow_mut(),
        );
        ring.poll(&mut woke).unwrap();
        assert!(read_src2.result().is_none());

        let enters_before_poll = ring.enter_count;
        for _ in 0..8 {
            ring.poll(&mut woke).unwrap();
        }
        assert_eq!(ring.enter_count, enters_before_poll);

        let writer2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            let mut f = pipe_w;
            std::io::Write::write_all(&mut f, b"poll").unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            ring.poll(&mut woke).unwrap();
            if read_src2.result().is_some() {
                break;
            }
            std::hint::spin_loop();
        }
        writer2.join().unwrap();
        drop(pipe_r);

        assert_eq!(
            read_src2
                .result()
                .expect("poll failed to reap COOP_TASKRUN completion via needs_kernel_enter")
                .unwrap(),
            4
        );
    }

    /// Verifies `spin_poll_io` performs zero `main_ring` syscalls while idle
    /// and reaps a delayed `main_ring` pipe completion without reactor sleeps.
    #[test]
    fn spin_poll_io_reaps_main_ring_without_idle_syscalls() {
        use std::os::fd::AsRawFd;

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (pipe_r, pipe_w) = nix::unistd::pipe().unwrap();
            let read_src = reactor.read_buffered(pipe_r.as_raw_fd(), u64::MAX, 4, None);
            read_src.add_waiter_single(std::task::Waker::noop());

            reactor.spin_poll_io().unwrap();
            assert!(read_src.result().is_none());

            let enters_idle = reactor.sys.main_ring_enter_count();
            for _ in 0..8 {
                assert!(
                    !reactor.spin_poll_io().unwrap(),
                    "idle spin_poll_io unexpectedly woke a task"
                );
            }
            assert_eq!(
                reactor.sys.main_ring_enter_count(),
                enters_idle,
                "idle spin_poll_io must make zero main_ring syscalls"
            );

            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                let mut f = std::fs::File::from(pipe_w);
                std::io::Write::write_all(&mut f, b"spin").unwrap();
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            let mut woke_by_spin = false;
            while Instant::now() < deadline {
                if reactor.spin_poll_io().unwrap() && read_src.result().is_some() {
                    woke_by_spin = true;
                    break;
                }
                std::hint::spin_loop();
            }
            writer.join().unwrap();
            drop(pipe_r);

            assert!(
                woke_by_spin,
                "spin_poll_io failed to reap main_ring completion"
            );
            assert_eq!(read_src.result().unwrap().unwrap(), 4);
        });
    }

    /// Regression test: if `eventfd_src` was consumed and is no longer
    /// installed when `wait` attempts to sleep, `wait` either reinstalls it
    /// cleanly before entering `sleep_unless_woken` or skips sleeping without
    /// setting `should_notify` if reinstallation cannot submit.
    #[test]
    fn wait_reinstalls_uninstalled_eventfd_or_skips_sleep() {
        let reactor = bare_reactor();
        sys::write_eventfd(reactor.notifier.eventfd_fd());
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert!(
            !reactor.eventfd_src.is_installed().unwrap(),
            "eventfd completion should have cleared installed flag"
        );

        sys::test_support::fail_next_submit("latency", libc::EBUSY);
        let slept = reactor
            .wait(|| None, Some(Duration::from_secs(60)), None, true, 0, || 0)
            .unwrap();
        assert!(
            !slept,
            "wait must not sleep when reinstalling eventfd_src fails to submit"
        );
        reactor.notifier.notify(false);
        assert!(
            !eventfd_was_written(&reactor.notifier),
            "skipped sleep must not leave should_notify armed"
        );

        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        sys::write_eventfd(reactor.notifier.eventfd_fd());
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert!(!reactor.eventfd_src.is_installed().unwrap());

        let start = Instant::now();
        let slept = reactor
            .wait(
                || None,
                Some(Duration::from_millis(15)),
                None,
                true,
                0,
                || 0,
            )
            .unwrap();
        assert!(slept);
        assert!(start.elapsed() >= Duration::from_millis(15));
        assert!(reactor.eventfd_src.is_installed().unwrap());
    }

    /// Regression test: `throughput_preemption_timeout_src` is elided (zero
    /// `main_ring` enters) while `main_ring` has fewer than `ring_depth`
    /// non-throughput operations pending, armed once pending reaches
    /// `ring_depth`, and dropped again once they complete.
    #[test]
    fn throughput_preemption_timer_is_elided_below_ring_depth_and_armed_at_depth() {
        let notifier = sys::new_sleep_notifier().unwrap();
        let pool = BlockingThreadPool::new(PoolPlacement::Unbound(1), notifier.clone()).unwrap();
        let depth = 8;
        let reactor = Reactor::new(notifier, 0, depth, pool, crate::RecvBuffers::none()).unwrap();

        let enters_before = reactor.main_ring_enter_count();
        for _ in 0..4 {
            reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
            let held = reactor.throughput_preemption_timeout_src.take();
            assert!(
                held.is_none(),
                "throughput preemption timer must be elided when main_ring is below ring_depth"
            );
        }
        assert_eq!(
            reactor.main_ring_enter_count(),
            enters_before,
            "idle passes must make zero main_ring io_uring_enter syscalls"
        );

        let canceled_tombstones: Vec<Source> = (0..depth)
            .map(|i| {
                let s = Source::new(IoRequirements::default(), -1, SourceType::Noop, None, None);
                if i == 0 {
                    s.set_timeout(Duration::from_secs(60));
                }
                reactor.nop(&s);
                s
            })
            .collect();
        drop(canceled_tombstones);
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        let held = reactor.throughput_preemption_timeout_src.take();
        assert!(
            held.is_none(),
            "canceled submission tombstones must not arm throughput_preemption_timeout_src"
        );

        let mixed_live: Vec<Source> = (0..depth - 1)
            .map(|_| {
                let s = Source::new(IoRequirements::default(), -1, SourceType::Noop, None, None);
                reactor.nop(&s);
                s
            })
            .collect();
        let mixed_canceled: Vec<Source> = (0..2)
            .map(|_| {
                let s = Source::new(IoRequirements::default(), -1, SourceType::Noop, None, None);
                reactor.nop(&s);
                s
            })
            .collect();
        drop(mixed_canceled);
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        let held = reactor.throughput_preemption_timeout_src.take();
        assert!(
            held.is_none(),
            "fewer than ring_depth live submissions plus canceled tombstones must not arm throughput_preemption_timeout_src"
        );
        for _ in 0..2 {
            reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        }
        drop(mixed_live);

        let nops: Vec<Source> = (0..depth)
            .map(|_| {
                let s = Source::new(IoRequirements::default(), -1, SourceType::Noop, None, None);
                reactor.nop(&s);
                s
            })
            .collect();
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        let held = reactor.throughput_preemption_timeout_src.take();
        assert!(
            held.is_some(),
            "throughput preemption timer must arm when pending ops reach ring_depth"
        );
        reactor.throughput_preemption_timeout_src.set(held);

        for _ in 0..2 {
            reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        }
        let held = reactor.throughput_preemption_timeout_src.take();
        assert!(
            held.is_none(),
            "stale throughput preemption timer must be dropped once pending ops fall below ring_depth"
        );
        drop(nops);
    }

    mod submit_soundness {
        use super::*;
        use std::{
            net::{Ipv4Addr, SocketAddr},
            os::fd::OwnedFd,
            task::Waker,
        };

        /// Minimal `UringCommon` stub backed by a real `UringQueueState` so
        /// submit-path probes exercise the real `queue_request_into_ring`,
        /// `peek_one_chain`, `extract_one_chain`, `fill_sqe`, and
        /// `process_one_event` without opening a kernel `io_uring` instance
        /// (allowing isolated Miri execution).
        struct MockRing {
            queue: ReactorQueue,
        }

        impl MockRing {
            fn new() -> Self {
                Self {
                    queue: UringQueueState::with_capacity(4),
                }
            }

            fn extract_next_chain(&self, map: &mut SourceMap) -> SmallVec<[UringDescriptor; 1]> {
                let mut queue = self.queue.borrow_mut();
                let chain = peek_one_chain(&queue.submissions, 4)
                    .expect("expected a queued submission chain");
                let mut now = None;
                extract_one_chain(map, &mut queue.submissions, chain, &mut now)
            }
        }

        impl UringCommon for MockRing {
            fn submission_queue(&mut self) -> ReactorQueue {
                self.queue.clone()
            }

            fn submit_sqes(&mut self) -> io::Result<usize> {
                unreachable!("MockRing does not submit to a kernel ring")
            }

            fn waiting_kernel_submission(&mut self) -> usize {
                unreachable!("MockRing does not track kernel SQEs")
            }

            fn in_kernel(&self) -> usize {
                unreachable!("MockRing does not track in-kernel SQEs")
            }

            fn waiting_kernel_collection(&mut self) -> usize {
                unreachable!("MockRing does not track kernel CQEs")
            }

            fn needs_kernel_enter(&mut self) -> bool {
                unreachable!("MockRing does not enter the kernel")
            }

            fn can_sleep(&mut self) -> bool {
                unreachable!("MockRing cannot sleep")
            }

            fn submit_one_event(&mut self, _queue: &mut VecDeque<UringDescriptor>) -> Option<bool> {
                unreachable!("MockRing exercises extract_one_chain and fill_sqe directly")
            }

            fn consume_one_event(&mut self) -> Option<bool> {
                unreachable!("MockRing exercises process_one_event directly")
            }

            fn name(&self) -> &'static str {
                "mock"
            }

            fn io_stats_mut(&mut self) -> &mut RingIoStats {
                unreachable!("MockRing does not track I/O stats")
            }

            fn io_stats_for_task_queue_mut(
                &mut self,
                _handle: TaskQueueHandle,
            ) -> &mut RingIoStats {
                unreachable!("MockRing does not track task-queue stats")
            }

            fn submitter(&mut self) -> io_uring::Submitter<'_> {
                unreachable!("MockRing has no io_uring submitter")
            }
        }

        /// Extracts the `off` / `addr2` field (`__u64`) from a `#[repr(C)]`
        /// `io_uring_sqe` (`squeue::Entry`) to verify secondary addresses
        /// (such as `Accept`'s `addrlen`, `Statx`'s buffer, or `RenameAt`'s
        /// `newpath`) encoded by `fill_sqe`.
        ///
        /// # Safety
        ///
        /// `squeue::Entry` is a `#[repr(C)]` 64-byte `io_uring_sqe` with no
        /// uninitialized padding in its `[u64; 8]` representation.
        fn sqe_off(entry: &squeue::Entry) -> u64 {
            let raw: [u64; 8] = unsafe { std::mem::transmute_copy(entry) };
            raw[1]
        }

        /// Extracts the `addr` field (`__u64`) from a `#[repr(C)]` `io_uring_sqe`
        /// (`squeue::Entry`) to verify the address encoded by `fill_sqe`.
        fn sqe_addr(entry: &squeue::Entry) -> u64 {
            let raw: [u64; 8] = unsafe { std::mem::transmute_copy(entry) };
            raw[2]
        }

        /// Extracts the `user_data` field (`__u64`) from a `#[repr(C)]`
        /// `io_uring_sqe` (`squeue::Entry`) to verify the tag encoded by
        /// `fill_sqe`.
        fn sqe_user_data(entry: &squeue::Entry) -> u64 {
            let raw: [u64; 8] = unsafe { std::mem::transmute_copy(entry) };
            raw[4]
        }

        /// Builds a synthetic `io_uring_cqe` (`cqueue::Entry`) with the given
        /// `user_data` and signed result code `res`.
        fn synthetic_cqe(user_data: u64, res: i32) -> cqueue::Entry {
            let raw: [u64; 2] = [user_data, res as u32 as u64];
            unsafe { std::mem::transmute(raw) }
        }

        fn connect_source(fd: Option<OwnedFd>, raw: RawFd, timeout: Option<Duration>) -> Source {
            let addr = SocketAddr::from(([127, 0, 0, 1], 8080));
            let storage = nix::sys::socket::SockaddrStorage::from(addr);
            let source = Source::new(
                IoRequirements::default(),
                raw,
                SourceType::Connect(fd, crate::sys::source::ConnectAddr::new(storage)),
                None,
                None,
            );
            if let Some(dur) = timeout {
                source.set_timeout(dur);
            }
            source
        }

        /// Verifies that `ConnectAddr`'s raw pointer encoded by the real submit
        /// path (`queue_request_into_ring` + `peek_one_chain` +
        /// `extract_one_chain` + `fill_sqe`) remains valid under strict
        /// provenance, Stacked Borrows, and Tree Borrows across subsequent
        /// `&mut InnerSource` retags and a `Dispatched` drop until
        /// `process_one_event` retires the CQE.
        #[test]
        fn connect_addr_survives_real_submit_path_and_dispatched_drop() {
            let source = connect_source(None, -1, None);
            let (addr_ptr, expected_len) = match &*source.source_type() {
                SourceType::Connect(_, addr) => addr.as_raw_parts(),
                other => panic!("unexpected source type: {other:?}"),
            };
            assert!(expected_len as usize >= std::mem::size_of::<libc::sockaddr_in>());

            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 1);
            let ud = ops[0].user_data;
            assert!(ud > 0 && !is_link_timeout_user_data(ud));
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), addr_ptr.addr() as u64);
            assert_eq!(sqe_user_data(&entry), ud);

            source.add_waiter_single(Waker::noop());
            {
                let mut inner = source.inner.borrow_mut();
                inner.wakers.result = Some(Ok(0));
                inner.timeout = None;
            }

            let sin = unsafe { std::ptr::read(addr_ptr.cast::<libc::sockaddr_in>()) };
            assert_eq!(u16::from_be(sin.sin_port), 8080);
            assert_eq!(
                u32::from_be(sin.sin_addr.s_addr),
                u32::from(Ipv4Addr::LOCALHOST)
            );

            drop(source);
            assert_eq!(ring.queue.borrow().cancellations.len(), 1);

            let sin = unsafe { std::ptr::read(addr_ptr.cast::<libc::sockaddr_in>()) };
            assert_eq!(u16::from_be(sin.sin_port), 8080);
            assert_eq!(
                u32::from_be(sin.sin_addr.s_addr),
                u32::from(Ipv4Addr::LOCALHOST)
            );

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Verifies that a linked `LinkTimeout` pointer survives the real
        /// submit path (`queue_request_into_ring` + `peek_one_chain` +
        /// `extract_one_chain` + `fill_sqe`), subsequent `&mut InnerSource`
        /// retags (`add_waiter_single` / `wakers.result`), a `Dispatched`
        /// `Source::drop`, and retirement of the main operation's CQE under
        /// strict provenance, Stacked Borrows, and Tree Borrows until the
        /// `LinkTimeout`'s own CQE retires.
        #[test]
        fn link_timeout_pointer_survives_real_submit_path_and_dispatched_drop() {
            let source = connect_source(None, -1, Some(Duration::new(60, 250_000)));
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);
            assert_eq!(map.occupied(), 1);
            assert_eq!(map.link_timeout_occupied(), 1);

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 2);
            let connect_ud = ops[0].user_data;
            let timeout_ud = ops[1].user_data;
            assert!(connect_ud > 0 && !is_link_timeout_user_data(connect_ud));
            assert!(is_link_timeout_user_data(timeout_ud));
            let ts_ptr = match ops[1].args {
                UringOpDescriptor::LinkTimeout(ptr) => ptr,
                ref other => panic!("expected LinkTimeout descriptor, got {other:?}"),
            };

            let connect_entry = fill_sqe(&ops[0], |_| None, &mut map);
            let timeout_entry = fill_sqe(&ops[1], |_| None, &mut map);
            assert_eq!(sqe_user_data(&connect_entry), connect_ud);
            assert_eq!(sqe_user_data(&timeout_entry), timeout_ud);
            assert_eq!(sqe_addr(&timeout_entry), ts_ptr.addr() as u64);

            source.add_waiter_single(Waker::noop());
            {
                let mut inner = source.inner.borrow_mut();
                inner.wakers.result = None;
            }

            let ts = unsafe { std::ptr::read(ts_ptr) };
            assert_eq!((ts.tv_sec, ts.tv_nsec), (60, 250_000));

            drop(source);

            let ts = unsafe { std::ptr::read(ts_ptr) };
            assert_eq!((ts.tv_sec, ts.tv_nsec), (60, 250_000));

            let map = Rc::new(RefCell::new(map));
            let main_processed = process_one_event(
                Some(synthetic_cqe(connect_ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("connect CQE must be processed");
            assert!(main_processed.retired);
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 1);

            let ts = unsafe { std::ptr::read(ts_ptr) };
            assert_eq!((ts.tv_sec, ts.tv_nsec), (60, 250_000));

            let lt_processed = process_one_event(
                Some(synthetic_cqe(timeout_ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("link-timeout CQE must be processed");
            assert!(matches!(
                lt_processed.waiters,
                crate::sys::TakenWaiters::None
            ));
            assert!(lt_processed.retired);
            assert!(lt_processed.deferred_throttle.is_none());
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Simulates a partial kernel `io_submit_sqes` under memory pressure
        /// where the kernel consumes only `Connect` and leaves the trailing
        /// `LinkTimeout` SQE stranded in the submission ring. Even after
        /// `Connect`'s CQE retires and the `Source` drops, `SourceMap` keeps
        /// the `PinnedTimespec` alive so the next `io_uring_enter` reading
        /// `sqe->addr` inside `__io_timeout_prep` stays sound under strict
        /// provenance, Stacked Borrows, and Tree Borrows until the
        /// `LinkTimeout`'s own `-EINVAL` CQE retires.
        #[test]
        fn link_timeout_survives_partial_kernel_submit_under_oom() {
            let source = connect_source(None, -1, Some(Duration::new(30, 500_000)));
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);
            assert_eq!(map.occupied(), 1);
            assert_eq!(map.link_timeout_occupied(), 1);

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 2);
            let connect_ud = ops[0].user_data;
            let timeout_ud = ops[1].user_data;
            assert!(is_link_timeout_user_data(timeout_ud));
            let ts_ptr = match ops[1].args {
                UringOpDescriptor::LinkTimeout(ptr) => ptr,
                ref other => panic!("expected LinkTimeout descriptor, got {other:?}"),
            };

            let _connect_entry = fill_sqe(&ops[0], |_| None, &mut map);
            let timeout_entry = fill_sqe(&ops[1], |_| None, &mut map);
            assert_eq!(sqe_user_data(&timeout_entry), timeout_ud);
            assert_eq!(sqe_addr(&timeout_entry), ts_ptr.addr() as u64);

            let map = Rc::new(RefCell::new(map));
            let main_processed = process_one_event(
                Some(synthetic_cqe(connect_ud, 0)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("connect CQE must be processed");
            assert!(main_processed.retired);
            assert!(matches!(source.result(), Some(Ok(0))));

            drop(source);
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 1);

            let sqe_ts_ptr = ts_ptr.with_addr(sqe_addr(&timeout_entry) as usize);
            let ts = unsafe { std::ptr::read(sqe_ts_ptr) };
            assert_eq!((ts.tv_sec, ts.tv_nsec), (30, 500_000));

            let lt_processed = process_one_event(
                Some(synthetic_cqe(timeout_ud, -libc::EINVAL)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("stranded link-timeout CQE must be processed");
            assert!(matches!(
                lt_processed.waiters,
                crate::sys::TakenWaiters::None
            ));
            assert!(lt_processed.retired);
            assert!(lt_processed.deferred_throttle.is_none());
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Reconfiguring a source's timeout with `set_timeout` after its main
        /// operation retires but before the trailing `LinkTimeout` CQE is
        /// reaped replaces only `InnerSource::timeout`'s `PinnedTimespec`
        /// handle; `SourceMap` keeps the original `PinnedTimespec` alive until
        /// that `LinkTimeout` CQE retires.
        #[test]
        fn set_timeout_after_completion_preserves_inflight_link_timeout() {
            let source = connect_source(None, -1, Some(Duration::new(15, 750_000)));
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 2);
            let connect_ud = ops[0].user_data;
            let timeout_ud = ops[1].user_data;
            let ts_ptr = match ops[1].args {
                UringOpDescriptor::LinkTimeout(ptr) => ptr,
                ref other => panic!("expected LinkTimeout descriptor, got {other:?}"),
            };

            let _connect_entry = fill_sqe(&ops[0], |_| None, &mut map);
            let timeout_entry = fill_sqe(&ops[1], |_| None, &mut map);
            assert_eq!(sqe_addr(&timeout_entry), ts_ptr.addr() as u64);

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(connect_ud, 0)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 1);

            assert_eq!(
                source.set_timeout(Duration::new(90, 125_000)),
                Some(Duration::new(15, 750_000))
            );

            let sqe_ts_ptr = ts_ptr.with_addr(sqe_addr(&timeout_entry) as usize);
            let ts = unsafe { std::ptr::read(sqe_ts_ptr) };
            assert_eq!((ts.tv_sec, ts.tv_nsec), (15, 750_000));

            process_one_event(
                Some(synthetic_cqe(timeout_ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Verifies normal timed completions in both CQE orders (main op first
        /// then `LinkTimeout` `-ECANCELED`, and `LinkTimeout` `-ETIME` first
        /// then main op `-ECANCELED` transmuted to `ETIMEDOUT`), as well as
        /// `SourceMap` link-timeout slot reuse across operations.
        #[test]
        fn normal_timed_completion_retires_both_source_and_link_timeout() {
            let mut ring = MockRing::new();
            let map = Rc::new(RefCell::new(SourceMap::default()));

            let source1 = connect_source(None, -1, Some(Duration::from_secs(10)));
            queue_request_into_ring(
                &mut ring,
                &source1,
                UringOpDescriptor::Connect,
                &mut map.borrow_mut(),
            );
            let ops1 = ring.extract_next_chain(&mut map.borrow_mut());
            assert_eq!(ops1.len(), 2);
            let connect_ud1 = ops1[0].user_data;
            let timeout_ud1 = ops1[1].user_data;
            assert_eq!(timeout_ud1, to_link_timeout_user_data(0));
            let _ = fill_sqe(&ops1[0], |_| None, &mut map.borrow_mut());
            let _ = fill_sqe(&ops1[1], |_| None, &mut map.borrow_mut());

            let p1 = process_one_event(
                Some(synthetic_cqe(connect_ud1, 0)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("connect CQE must be processed");
            assert!(p1.retired);
            assert!(matches!(source1.result(), Some(Ok(0))));
            drop(source1);
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 1);

            let lt1 = process_one_event(
                Some(synthetic_cqe(timeout_ud1, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("link-timeout CQE must be processed");
            assert!(matches!(lt1.waiters, crate::sys::TakenWaiters::None));
            assert!(lt1.retired);
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);

            let source2 = connect_source(None, -1, Some(Duration::from_secs(20)));
            queue_request_into_ring(
                &mut ring,
                &source2,
                UringOpDescriptor::Connect,
                &mut map.borrow_mut(),
            );
            let ops2 = ring.extract_next_chain(&mut map.borrow_mut());
            assert_eq!(ops2.len(), 2);
            let connect_ud2 = ops2[0].user_data;
            let timeout_ud2 = ops2[1].user_data;
            assert_eq!(
                timeout_ud2,
                to_link_timeout_user_data(0),
                "freed link-timeout slot 0 must be reused"
            );
            let _ = fill_sqe(&ops2[0], |_| None, &mut map.borrow_mut());
            let _ = fill_sqe(&ops2[1], |_| None, &mut map.borrow_mut());

            let lt2 = process_one_event(
                Some(synthetic_cqe(timeout_ud2, -libc::ETIME)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("link-timeout CQE must be processed");
            assert!(matches!(lt2.waiters, crate::sys::TakenWaiters::None));
            assert!(lt2.retired);
            assert_eq!(map.borrow().occupied(), 1);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);

            let p2 = process_one_event(
                Some(synthetic_cqe(connect_ud2, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            )
            .expect("connect CQE must be processed");
            assert!(p2.retired);
            let err = source2
                .result()
                .expect("timed-out connect must have result")
                .expect_err("timed-out connect must fail");
            assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
            drop(source2);
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Verifies that standalone `IORING_OP_TIMEOUT` pointers (both finite
        /// heap-pinned `TimeoutSpec::Pinned` and static `TimeoutSpec::Max`)
        /// survive `queue_request_into_ring`, `extract_one_chain`, `fill_sqe`,
        /// `result()`, `add_waiter_single`, and a `Dispatched` drop until CQE
        /// retirement.
        #[test]
        fn timeout_source_pointer_survives_real_submit_path_and_dispatched_drop() {
            for (spec, expected_sec, expected_nsec) in [
                (
                    TimeoutSpec::from_duration(Duration::new(5, 500_000)),
                    5,
                    500_000,
                ),
                (TimeoutSpec::Max, i64::MAX, 999_999_999),
            ] {
                let source = Source::new(
                    IoRequirements::default(),
                    -1,
                    SourceType::Timeout(spec, 0),
                    None,
                    None,
                );
                let ts_ptr = match &*source.source_type() {
                    SourceType::Timeout(ts, _) => ts.as_raw_ptr(),
                    other => panic!("unexpected source type: {other:?}"),
                };

                let mut ring = MockRing::new();
                let mut map = SourceMap::default();
                queue_request_into_ring(
                    &mut ring,
                    &source,
                    UringOpDescriptor::Timeout(ts_ptr, 0),
                    &mut map,
                );

                let ops = ring.extract_next_chain(&mut map);
                assert_eq!(ops.len(), 1);
                let ud = ops[0].user_data;
                let entry = fill_sqe(&ops[0], |_| None, &mut map);
                assert_eq!(sqe_addr(&entry), ts_ptr.addr() as u64);
                assert_eq!(sqe_user_data(&entry), ud);

                assert!(source.result().is_none());
                source.add_waiter_single(Waker::noop());

                let ts = unsafe { std::ptr::read(ts_ptr) };
                assert_eq!((ts.tv_sec, ts.tv_nsec), (expected_sec, expected_nsec));

                drop(source);

                let ts = unsafe { std::ptr::read(ts_ptr) };
                assert_eq!((ts.tv_sec, ts.tv_nsec), (expected_sec, expected_nsec));

                let map = Rc::new(RefCell::new(map));
                process_one_event(
                    Some(synthetic_cqe(ud, -libc::ETIME)),
                    |_| None,
                    |_, r| r,
                    map.clone(),
                    0,
                );
                assert_eq!(map.borrow().occupied(), 0);
                assert_eq!(map.borrow().link_timeout_occupied(), 0);
            }
        }

        /// Dropping an `Enqueued` source with a linked timeout cancels and
        /// drains the entire linked chain in `extract_one_chain`, leaving zero
        /// entries for `fill_sqe` and freeing both the `SourceMap` source slot
        /// and its `LinkTimeout` slot cleanly.
        #[test]
        fn enqueued_drop_drains_linked_chain_without_fill_sqe() {
            let source = connect_source(None, -1, Some(Duration::from_secs(60)));
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);
            assert_eq!(ring.queue.borrow().submissions.len(), 2);
            assert_eq!(map.occupied(), 1);
            assert_eq!(map.link_timeout_occupied(), 1);

            drop(source);

            let ops = ring.extract_next_chain(&mut map);
            assert!(ops.is_empty());
            assert!(ring.queue.borrow().submissions.is_empty());
            assert!(ring.queue.borrow().cancellations.is_empty());
            assert_eq!(map.occupied(), 0);
            assert_eq!(map.link_timeout_occupied(), 0);
        }

        /// Modifying a source's timeout after it has been enqueued would
        /// desynchronize `InnerSource::timeout` (which controls `ECANCELED` to
        /// `ETIMEDOUT` transmutation) from the already-queued operation and
        /// linked timeout, so `set_timeout` rejects the call.
        #[test]
        #[should_panic(expected = "cannot modify timeout while source is enqueued")]
        fn set_timeout_while_enqueued_panics() {
            let source = connect_source(None, -1, Some(Duration::from_secs(60)));
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);
            let _ = source.set_timeout(Duration::from_secs(30));
        }

        /// Verifies that `Accept` encodes null address and length pointers (no
        /// peer-address output buffer allocation) with `SOCK_CLOEXEC`, survives
        /// `queue_request_into_ring`, `extract_one_chain`, `add_waiter_single`,
        /// `result()`, `Debug` formatting, and a `Dispatched` drop until
        /// `process_one_event` retires the CQE, and drains cleanly on an
        /// `Enqueued` drop without calling `fill_sqe`.
        #[test]
        fn accept_survives_real_submit_path_and_dispatched_drop() {
            let source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Accept,
                None,
                None,
            );
            assert!(source.source_type().creates_fd());

            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Accept, &mut map);

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 1);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), 0);
            assert_eq!(sqe_off(&entry), 0);
            assert_eq!(sqe_user_data(&entry), ud);

            source.add_waiter_single(Waker::noop());
            assert!(source.result().is_none());
            let _ = format!("{source:?}");
            {
                let mut inner = source.inner.borrow_mut();
                inner.latency_sensitive = true;
            }

            drop(source);
            assert_eq!(ring.queue.borrow().cancellations.len(), 1);

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);

            let enqueued_source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Accept,
                None,
                None,
            );
            let mut map2 = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &enqueued_source,
                UringOpDescriptor::Accept,
                &mut map2,
            );
            drop(enqueued_source);
            assert!(ring.extract_next_chain(&mut map2).is_empty());
            assert_eq!(map2.occupied(), 0);
        }

        /// Verifies that `SockSendMsg` resolves its heap-pinned
        /// `SendMsgStorage` inside `fill_sqe` and that `msghdr`, `msg_iov`,
        /// `iov_base`, and `msg_name` survive `queue_request_into_ring`,
        /// `extract_one_chain`, linked timeouts, `&mut InnerSource` borrows,
        /// `Debug` formatting, and a `Dispatched` drop until CQE retirement.
        ///
        /// # Safety
        ///
        /// Simulated kernel reads dereference the `SendMsgStorage` and
        /// `DmaBuffer` retained in `SourceMap` until `process_one_event`
        /// retires the main and `LinkTimeout` CQEs.
        #[test]
        fn sendmsg_survives_real_submit_path_and_dispatched_drop() {
            let mut buf = DmaBuffer::new(16).unwrap();
            buf.as_bytes_mut()[..7].copy_from_slice(b"sendmsg");
            buf.trim_to_size(7);
            let peer =
                nix::sys::socket::SockaddrStorage::from(SocketAddr::from(([127, 0, 0, 1], 8181)));
            let peer_len = nix::sys::socket::SockaddrLike::len(&peer);
            let source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockSendMsg(crate::sys::source::SendMsgStorage::new(buf, peer)),
                None,
                None,
            );
            source.set_timeout(Duration::from_secs(10));

            let hdr_ptr = match &*source.source_type() {
                SourceType::SockSendMsg(storage) => storage.as_msghdr_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &source,
                UringOpDescriptor::SockSendMsg(0),
                &mut map,
            );

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 2);
            let send_ud = ops[0].user_data;
            let timeout_ud = ops[1].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            let _timeout_entry = fill_sqe(&ops[1], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), hdr_ptr.addr() as u64);
            assert_eq!(sqe_user_data(&entry), send_ud);

            source.add_waiter_single(Waker::noop());
            assert!(source.result().is_none());
            let _ = format!("{source:?}");
            {
                let mut inner = source.inner.borrow_mut();
                inner.latency_sensitive = true;
            }

            let sqe_hdr_ptr = hdr_ptr.with_addr(sqe_addr(&entry) as usize);
            let check_kernel_read = |ptr: *const libc::msghdr| unsafe {
                let hdr = std::ptr::read(ptr);
                assert_eq!(hdr.msg_iovlen as usize, 1);
                assert_eq!(hdr.msg_namelen, peer_len);
                let iov = std::ptr::read(hdr.msg_iov);
                assert_eq!(iov.iov_len, 7);
                let payload = std::slice::from_raw_parts(iov.iov_base.cast::<u8>(), iov.iov_len);
                assert_eq!(payload, b"sendmsg");
                let sin = std::ptr::read(hdr.msg_name.cast::<libc::sockaddr_in>());
                assert_eq!(i32::from(sin.sin_family), libc::AF_INET);
                assert_eq!(u16::from_be(sin.sin_port), 8181);
                assert_eq!(
                    u32::from_be(sin.sin_addr.s_addr),
                    u32::from(Ipv4Addr::LOCALHOST)
                );
            };
            check_kernel_read(sqe_hdr_ptr);

            drop(source);
            assert_eq!(ring.queue.borrow().cancellations.len(), 1);
            check_kernel_read(sqe_hdr_ptr);

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(send_ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            process_one_event(
                Some(synthetic_cqe(timeout_ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(map.borrow().link_timeout_occupied(), 0);
        }

        /// Verifies `SockRecvMsg` through the real submit, kernel-write,
        /// borrow, completion (`into_sockaddr`), and `Dispatched`-drop paths
        /// under strict provenance, Stacked Borrows, and Tree Borrows.
        ///
        /// # Safety
        ///
        /// Simulated kernel reads/writes target the `RecvMsgStorage` and
        /// `DmaBuffer` retained in `SourceMap` until `process_one_event`
        /// retires each CQE; `into_sockaddr` runs only after CQE retirement.
        #[test]
        fn recvmsg_survives_real_submit_path_completion_and_dispatched_drop() {
            let source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecvMsg(None, crate::sys::source::RecvMsgStorage::new()),
                None,
                None,
            );
            let hdr_ptr = match &*source.source_type() {
                SourceType::SockRecvMsg(_, storage) => storage.as_msghdr_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &source,
                UringOpDescriptor::SockRecvMsg(32, 0),
                &mut map,
            );

            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 1);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), hdr_ptr.addr() as u64);
            assert_eq!(sqe_user_data(&entry), ud);

            source.add_waiter_single(Waker::noop());
            assert!(source.result().is_none());
            let _ = format!("{source:?}");

            let peer = nix::sys::socket::SockaddrIn::from(std::net::SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                9292,
            ));
            let peer_len = nix::sys::socket::SockaddrLike::len(&peer);
            let sqe_hdr_ptr = hdr_ptr.with_addr(sqe_addr(&entry) as usize);
            unsafe {
                let iov_ptr = std::ptr::addr_of!((*sqe_hdr_ptr).msg_iov).read();
                let iov = std::ptr::read(iov_ptr);
                assert_eq!(iov.iov_len, 32);
                std::ptr::copy_nonoverlapping(b"recvmsg".as_ptr(), iov.iov_base.cast::<u8>(), 7);
                let name_ptr = std::ptr::addr_of!((*sqe_hdr_ptr).msg_name).read();
                std::ptr::copy_nonoverlapping(
                    nix::sys::socket::SockaddrLike::as_ptr(&peer).cast::<u8>(),
                    name_ptr.cast::<u8>(),
                    peer_len as usize,
                );
                std::ptr::addr_of_mut!((*sqe_hdr_ptr).msg_namelen).write(peer_len);
            }

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, 7)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            assert_eq!(source.result().unwrap().unwrap(), 7);

            match source.extract_source_type() {
                SourceType::SockRecvMsg(Some(buf), storage) => {
                    assert_eq!(&buf.as_bytes()[..7], b"recvmsg");
                    let decoded: nix::sys::socket::SockaddrIn =
                        unsafe { storage.into_sockaddr().unwrap() };
                    assert_eq!(decoded.ip(), Ipv4Addr::LOCALHOST);
                    assert_eq!(decoded.port(), 9292);
                }
                other => panic!("unexpected source type: {other:?}"),
            }

            let dropped_source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecvMsg(None, crate::sys::source::RecvMsgStorage::new()),
                None,
                None,
            );
            dropped_source.set_timeout(Duration::from_secs(5));
            let dropped_hdr_ptr = match &*dropped_source.source_type() {
                SourceType::SockRecvMsg(_, storage) => storage.as_msghdr_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            let mut map2 = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &dropped_source,
                UringOpDescriptor::SockRecvMsg(16, 0),
                &mut map2,
            );
            let ops2 = ring.extract_next_chain(&mut map2);
            assert_eq!(ops2.len(), 2);
            let recv_ud2 = ops2[0].user_data;
            let timeout_ud2 = ops2[1].user_data;
            let entry2 = fill_sqe(&ops2[0], |_| None, &mut map2);
            let _timeout_entry2 = fill_sqe(&ops2[1], |_| None, &mut map2);
            assert_eq!(sqe_addr(&entry2), dropped_hdr_ptr.addr() as u64);

            drop(dropped_source);
            let sqe_hdr_ptr2 = dropped_hdr_ptr.with_addr(sqe_addr(&entry2) as usize);
            unsafe {
                let iov = std::ptr::read(std::ptr::addr_of!((*sqe_hdr_ptr2).msg_iov).read());
                std::ptr::write(iov.iov_base.cast::<u8>(), 0x5A);
                std::ptr::addr_of_mut!((*sqe_hdr_ptr2).msg_namelen).write(0);
            }

            let map2 = Rc::new(RefCell::new(map2));
            process_one_event(
                Some(synthetic_cqe(recv_ud2, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map2.clone(),
                0,
            );
            process_one_event(
                Some(synthetic_cqe(timeout_ud2, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map2.clone(),
                0,
            );
            assert_eq!(map2.borrow().occupied(), 0);
            assert_eq!(map2.borrow().link_timeout_occupied(), 0);
        }

        /// Verifies that zero-length `SockRecv` and `SockRecvMsg` descriptors
        /// build valid SQEs without allocating a `DmaBuffer`, leave the buffer
        /// slot `None`, and still decode peer addresses cleanly on completion.
        ///
        /// # Safety
        ///
        /// Simulated kernel writes target `msg_name` and `msg_namelen` in the
        /// `RecvMsgStorage` retained by `SourceMap` until `process_one_event`
        /// retires the CQE.
        #[test]
        fn empty_sock_recv_and_recvmsg_build_sqes_without_allocating() {
            let recv_source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecv(None),
                None,
                None,
            );
            let mut ring = MockRing::new();
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &recv_source,
                UringOpDescriptor::SockRecv(0, libc::MSG_PEEK),
                &mut map,
            );
            let ops = ring.extract_next_chain(&mut map);
            assert_eq!(ops.len(), 1);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), 0);
            assert_eq!(sqe_user_data(&entry), ud);
            assert!(matches!(
                &*recv_source.source_type(),
                SourceType::SockRecv(None)
            ));

            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, 0)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(recv_source.result().unwrap().unwrap(), 0);
            assert!(matches!(
                recv_source.extract_source_type(),
                SourceType::SockRecv(None)
            ));

            let recvmsg_source = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecvMsg(None, crate::sys::source::RecvMsgStorage::new()),
                None,
                None,
            );
            let hdr_ptr = match &*recvmsg_source.source_type() {
                SourceType::SockRecvMsg(_, storage) => storage.as_msghdr_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };
            let mut map2 = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &recvmsg_source,
                UringOpDescriptor::SockRecvMsg(0, libc::MSG_PEEK),
                &mut map2,
            );
            let ops2 = ring.extract_next_chain(&mut map2);
            assert_eq!(ops2.len(), 1);
            let ud2 = ops2[0].user_data;
            let entry2 = fill_sqe(&ops2[0], |_| None, &mut map2);
            assert_eq!(sqe_addr(&entry2), hdr_ptr.addr() as u64);
            assert!(matches!(
                &*recvmsg_source.source_type(),
                SourceType::SockRecvMsg(None, _)
            ));

            let peer = nix::sys::socket::SockaddrIn::from(std::net::SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                4321,
            ));
            let peer_len = nix::sys::socket::SockaddrLike::len(&peer);
            let sqe_hdr_ptr = hdr_ptr.with_addr(sqe_addr(&entry2) as usize);
            unsafe {
                assert!(std::ptr::addr_of!((*sqe_hdr_ptr).msg_iov).read().is_null());
                assert_eq!(std::ptr::addr_of!((*sqe_hdr_ptr).msg_iovlen).read(), 0);
                let name_ptr = std::ptr::addr_of!((*sqe_hdr_ptr).msg_name).read();
                std::ptr::copy_nonoverlapping(
                    nix::sys::socket::SockaddrLike::as_ptr(&peer).cast::<u8>(),
                    name_ptr.cast::<u8>(),
                    peer_len as usize,
                );
                std::ptr::addr_of_mut!((*sqe_hdr_ptr).msg_namelen).write(peer_len);
            }

            let map2 = Rc::new(RefCell::new(map2));
            process_one_event(
                Some(synthetic_cqe(ud2, 0)),
                |_| None,
                |_, r| r,
                map2.clone(),
                0,
            );
            assert_eq!(recvmsg_source.result().unwrap().unwrap(), 0);
            match recvmsg_source.extract_source_type() {
                SourceType::SockRecvMsg(None, storage) => {
                    let decoded: nix::sys::socket::SockaddrIn =
                        unsafe { storage.into_sockaddr().unwrap() };
                    assert_eq!(decoded.ip(), Ipv4Addr::LOCALHOST);
                    assert_eq!(decoded.port(), 4321);
                }
                other => panic!("unexpected source type: {other:?}"),
            }
        }

        /// Verifies the exact `SleepableRing::install_eventfd` lifecycle
        /// (`add_source` -> `fill_sqe(Read(0, 8))` -> `source_type_mut()`
        /// setting `installed = true` -> `is_installed()` -> simulated kernel
        /// `u64` write -> `process_one_event` clearing `installed = false` ->
        /// second install cycle) under strict provenance, Stacked Borrows, and
        /// Tree Borrows.
        ///
        /// # Safety
        ///
        /// Simulated kernel writes target the heap-pinned `EventFdBuffer`
        /// owned by `eventfd_src` while `eventfd_src` and `SourceMap` remain
        /// live.
        #[test]
        fn foreign_notifier_survives_install_reuse_and_borrows() {
            let eventfd_src = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::ForeignNotifier(EventFdBuffer::new(), false),
                None,
                None,
            );
            let buf_ptr = match &*eventfd_src.source_type() {
                SourceType::ForeignNotifier(buf, _) => buf.as_mut_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };

            let mut ring = MockRing::new();
            let map = Rc::new(RefCell::new(SourceMap::default()));

            for counter in [1u64, 7u64] {
                let id = map
                    .borrow_mut()
                    .add_source(&eventfd_src, ring.submission_queue());
                let ud = to_user_data(id);
                let op = UringDescriptor {
                    fd: -1,
                    flags: squeue::Flags::empty(),
                    user_data: ud,
                    args: UringOpDescriptor::Read(0, 8),
                };
                let entry = fill_sqe(&op, |_| None, &mut map.borrow_mut());
                assert_eq!(sqe_addr(&entry), buf_ptr.addr() as u64);
                assert_eq!(sqe_user_data(&entry), ud);

                match &mut *eventfd_src.source_type_mut() {
                    SourceType::ForeignNotifier(_, installed) => *installed = true,
                    other => panic!("unexpected source type: {other:?}"),
                }
                assert_eq!(eventfd_src.is_installed(), Some(true));
                let _ = format!("{eventfd_src:?}");

                let sqe_buf_ptr = buf_ptr.with_addr(sqe_addr(&entry) as usize);
                unsafe {
                    std::ptr::write(sqe_buf_ptr.cast::<u64>(), counter);
                }

                process_one_event(
                    Some(synthetic_cqe(ud, 8)),
                    |_| None,
                    |mut src, res| {
                        if let SourceType::ForeignNotifier(_, installed) = &mut src.source_type {
                            *installed = false;
                        }
                        res
                    },
                    map.clone(),
                    0,
                );
                assert_eq!(eventfd_src.is_installed(), Some(false));
                assert_eq!(map.borrow().occupied(), 0);
                assert_eq!(
                    unsafe { std::ptr::read(sqe_buf_ptr.cast::<u64>()) },
                    counter
                );
            }
        }

        /// Audits every other pointer-bearing `UringOpDescriptor` /
        /// `SourceType` variant (`Open`, `Rename`, `Remove`, `CreateDir`,
        /// `StatxFd`, `Write` for DMA owned/shared and buffered `Vec<u8>`,
        /// `SockSend`, `Read`, `ReadFixed`, `SockRecv`, `SockRecvInto`)
        /// through `queue_request_into_ring`, `extract_one_chain`, `fill_sqe`,
        /// `&mut InnerSource` borrows, `Dispatched` drop, simulated kernel
        /// reads/writes, and `process_one_event` under strict provenance,
        /// Stacked Borrows, and Tree Borrows.
        ///
        /// # Safety
        ///
        /// All simulated kernel reads and writes target buffers owned by
        /// sources retained in `SourceMap` until `process_one_event` retires
        /// each CQE.
        #[test]
        fn audited_sibling_ops_survive_real_submit_path_and_dispatched_drop() {
            let mut ring = MockRing::new();

            let path1 =
                crate::sys::source::NativePath::try_from(std::path::Path::new("/tmp/a")).unwrap();
            let path2 =
                crate::sys::source::NativePath::try_from(std::path::Path::new("/tmp/b")).unwrap();

            for (source, make_op) in [
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Open(path1.clone()),
                        None,
                        None,
                    ),
                    (Box::new(|s: &Source| match &*s.source_type() {
                        SourceType::Open(p) => {
                            let ptr = p.as_ptr().cast::<u8>();
                            (UringOpDescriptor::Open(ptr, 0, 0), ptr, None)
                        }
                        _ => unreachable!(),
                    })
                        as Box<
                            dyn FnOnce(
                                &Source,
                            )
                                -> (UringOpDescriptor, *const u8, Option<*const u8>),
                        >),
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Rename(path1.clone(), path2.clone()),
                        None,
                        None,
                    ),
                    Box::new(|s: &Source| match &*s.source_type() {
                        SourceType::Rename(o, n) => {
                            let op = o.as_ptr().cast::<u8>();
                            let np = n.as_ptr().cast::<u8>();
                            (UringOpDescriptor::Rename(op, np), op, Some(np))
                        }
                        _ => unreachable!(),
                    }),
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Remove(path1.clone()),
                        None,
                        None,
                    ),
                    Box::new(|s: &Source| match &*s.source_type() {
                        SourceType::Remove(p) => {
                            let ptr = p.as_ptr().cast::<u8>();
                            (UringOpDescriptor::Remove(ptr), ptr, None)
                        }
                        _ => unreachable!(),
                    }),
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::CreateDir(path1),
                        None,
                        None,
                    ),
                    Box::new(|s: &Source| match &*s.source_type() {
                        SourceType::CreateDir(p) => {
                            let ptr = p.as_ptr().cast::<u8>();
                            (UringOpDescriptor::CreateDir(ptr, 0o755), ptr, None)
                        }
                        _ => unreachable!(),
                    }),
                ),
            ] {
                let (op, ptr1, ptr2) = make_op(&source);
                let mut map = SourceMap::default();
                queue_request_into_ring(&mut ring, &source, op, &mut map);
                let ops = ring.extract_next_chain(&mut map);
                let ud = ops[0].user_data;
                let entry = fill_sqe(&ops[0], |_| None, &mut map);
                assert_eq!(sqe_addr(&entry), ptr1.addr() as u64);
                if let Some(p2) = ptr2 {
                    assert_eq!(sqe_off(&entry), p2.addr() as u64);
                }
                let _ = format!("{source:?}");
                source.add_waiter_single(Waker::noop());
                drop(source);
                assert_eq!(unsafe { std::ptr::read(ptr1) }, b'/');
                if let Some(p2) = ptr2 {
                    assert_eq!(unsafe { std::ptr::read(p2) }, b'/');
                }
                let map = Rc::new(RefCell::new(map));
                process_one_event(
                    Some(synthetic_cqe(ud, -libc::ECANCELED)),
                    |_| None,
                    |_, r| r,
                    map.clone(),
                    0,
                );
                assert_eq!(map.borrow().occupied(), 0);
            }

            let statx_src = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Statx(crate::sys::source::StatxStorage::new()),
                None,
                None,
            );
            let statx_ptr = match &*statx_src.source_type() {
                SourceType::Statx(storage) => storage.as_mut_ptr(),
                _ => unreachable!(),
            };
            let mut map = SourceMap::default();
            queue_request_into_ring(&mut ring, &statx_src, UringOpDescriptor::StatxFd, &mut map);
            let ops = ring.extract_next_chain(&mut map);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_off(&entry), statx_ptr.addr() as u64);
            let _ = format!("{statx_src:?}");
            statx_src.add_waiter_single(Waker::noop());
            {
                let mut inner = statx_src.inner.borrow_mut();
                if let SourceType::Statx(storage) = &mut inner.source_type {
                    let _ = storage;
                }
            }
            unsafe {
                let sqe_statx_ptr = statx_ptr.with_addr(sqe_off(&entry) as usize);
                std::ptr::addr_of_mut!((*sqe_statx_ptr).stx_size).write(1234);
            }
            let _ = format!("{statx_src:?}");
            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, 0)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
            let extracted = statx_src.extract_statx().unwrap();
            assert_eq!(extracted.stx_size, 1234);

            let dropped_statx_src = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::Statx(crate::sys::source::StatxStorage::new()),
                None,
                None,
            );
            let dropped_statx_ptr = match &*dropped_statx_src.source_type() {
                SourceType::Statx(storage) => storage.as_mut_ptr(),
                _ => unreachable!(),
            };
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &dropped_statx_src,
                UringOpDescriptor::StatxFd,
                &mut map,
            );
            let ops = ring.extract_next_chain(&mut map);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_off(&entry), dropped_statx_ptr.addr() as u64);
            let _ = format!("{dropped_statx_src:?}");
            dropped_statx_src.add_waiter_single(Waker::noop());
            drop(dropped_statx_src);
            unsafe {
                let sqe_statx_ptr = dropped_statx_ptr.with_addr(sqe_off(&entry) as usize);
                std::ptr::addr_of_mut!((*sqe_statx_ptr).stx_size).write(5678);
            }
            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, -libc::ECANCELED)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);

            let mut owned_dma = DmaBuffer::new(16).unwrap();
            owned_dma.as_bytes_mut()[0] = 0x11;
            let mut shared_dma = DmaBuffer::new(16).unwrap();
            shared_dma.as_bytes_mut()[0] = 0x22;
            let mut send_dma = DmaBuffer::new(16).unwrap();
            send_dma.as_bytes_mut()[0] = 0x33;

            for (source, expected) in [
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Write(
                            PollableStatus::NonPollable(DirectIo::Disabled),
                            IoBuffer::DmaSource(crate::sys::DmaSource::Owned(owned_dma)),
                        ),
                        None,
                        None,
                    ),
                    0x11u8,
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Write(
                            PollableStatus::NonPollable(DirectIo::Enabled),
                            IoBuffer::DmaSource(crate::sys::DmaSource::Shared(Rc::new(shared_dma))),
                        ),
                        None,
                        None,
                    ),
                    0x22u8,
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Write(
                            PollableStatus::NonPollable(DirectIo::Disabled),
                            IoBuffer::Buffered(vec![0x44u8; 16]),
                        ),
                        None,
                        None,
                    ),
                    0x44u8,
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::SockSend(send_dma),
                        None,
                        None,
                    ),
                    0x33u8,
                ),
            ] {
                let (op, ptr) = match &*source.source_type() {
                    SourceType::Write(_, IoBuffer::DmaSource(b)) => {
                        let p = b.as_ptr();
                        (UringOpDescriptor::Write(p, b.len(), 0), p)
                    }
                    SourceType::Write(_, IoBuffer::Buffered(b)) => {
                        let p = b.as_ptr();
                        (UringOpDescriptor::Write(p, b.len(), 0), p)
                    }
                    SourceType::SockSend(b) => {
                        let p = b.as_ptr();
                        (UringOpDescriptor::SockSend(p, b.len(), 0), p)
                    }
                    _ => unreachable!(),
                };
                let mut map = SourceMap::default();
                queue_request_into_ring(&mut ring, &source, op, &mut map);
                let ops = ring.extract_next_chain(&mut map);
                let ud = ops[0].user_data;
                let entry = fill_sqe(&ops[0], |_| None, &mut map);
                assert_eq!(sqe_addr(&entry), ptr.addr() as u64);
                let _ = format!("{source:?}");
                source.add_waiter_single(Waker::noop());
                drop(source);
                assert_eq!(unsafe { std::ptr::read(ptr) }, expected);
                let map = Rc::new(RefCell::new(map));
                process_one_event(
                    Some(synthetic_cqe(ud, 16)),
                    |_| None,
                    |_, r| r,
                    map.clone(),
                    0,
                );
                assert_eq!(map.borrow().occupied(), 0);
            }

            for (source, op) in [
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Read(PollableStatus::NonPollable(DirectIo::Disabled), None),
                        None,
                        None,
                    ),
                    UringOpDescriptor::Read(0, 16),
                ),
                (
                    Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Read(PollableStatus::NonPollable(DirectIo::Enabled), None),
                        None,
                        None,
                    ),
                    UringOpDescriptor::ReadFixed(0, 16),
                ),
            ] {
                let mut map = SourceMap::default();
                queue_request_into_ring(&mut ring, &source, op, &mut map);
                let ops = ring.extract_next_chain(&mut map);
                let ud = ops[0].user_data;
                let mut allocated_ptr = None;
                let entry = fill_sqe(
                    &ops[0],
                    |size| {
                        let mut buf = DmaBuffer::new(size)?;
                        allocated_ptr = Some(buf.as_mut_ptr());
                        Some(buf)
                    },
                    &mut map,
                );
                let ptr = allocated_ptr.expect("Read/ReadFixed must invoke buffer_allocation");
                assert_eq!(sqe_addr(&entry), ptr.addr() as u64);
                let _ = format!("{source:?}");
                source.add_waiter_single(Waker::noop());
                drop(source);
                unsafe {
                    std::ptr::write(ptr.with_addr(sqe_addr(&entry) as usize), 0xAB);
                }
                let map = Rc::new(RefCell::new(map));
                process_one_event(
                    Some(synthetic_cqe(ud, 1)),
                    |_| None,
                    |_, r| r,
                    map.clone(),
                    0,
                );
                assert_eq!(map.borrow().occupied(), 0);
            }

            let sock_recv_src = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecv(None),
                None,
                None,
            );
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &sock_recv_src,
                UringOpDescriptor::SockRecv(16, 0),
                &mut map,
            );
            let ops = ring.extract_next_chain(&mut map);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            let recv_ptr = match &mut *sock_recv_src.source_type_mut() {
                SourceType::SockRecv(Some(b)) => b.as_mut_ptr(),
                other => panic!("unexpected source type: {other:?}"),
            };
            assert_eq!(sqe_addr(&entry), recv_ptr.addr() as u64);
            let _ = format!("{sock_recv_src:?}");
            sock_recv_src.add_waiter_single(Waker::noop());
            drop(sock_recv_src);
            unsafe {
                std::ptr::write(recv_ptr.with_addr(sqe_addr(&entry) as usize), 0xAB);
            }
            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, 1)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);

            let mut rx_buf = crate::net::OwnedRxBuf::new(vec![0u8; 16]);
            let pre_rx_ptr = rx_buf.as_mut_ptr();
            let recv_into_src = Source::new(
                IoRequirements::default(),
                -1,
                SourceType::SockRecvInto(Some(rx_buf)),
                None,
                None,
            );
            let mut map = SourceMap::default();
            queue_request_into_ring(
                &mut ring,
                &recv_into_src,
                UringOpDescriptor::SockRecvInto(0),
                &mut map,
            );
            let ops = ring.extract_next_chain(&mut map);
            let ud = ops[0].user_data;
            let entry = fill_sqe(&ops[0], |_| None, &mut map);
            assert_eq!(sqe_addr(&entry), pre_rx_ptr.addr() as u64);
            let _ = format!("{recv_into_src:?}");
            recv_into_src.add_waiter_single(Waker::noop());
            unsafe {
                std::ptr::write(pre_rx_ptr.with_addr(sqe_addr(&entry) as usize), 0xCD);
            }
            let _ = format!("{recv_into_src:?}");
            drop(recv_into_src);
            unsafe {
                std::ptr::write(pre_rx_ptr.with_addr(sqe_addr(&entry) as usize).add(1), 0xEF);
            }
            let map = Rc::new(RefCell::new(map));
            process_one_event(
                Some(synthetic_cqe(ud, 2)),
                |_| None,
                |_, r| r,
                map.clone(),
                0,
            );
            assert_eq!(map.borrow().occupied(), 0);
        }

        #[cfg(not(miri))]
        mod fd_lifecycle {
            use super::*;
            use std::{
                os::fd::AsRawFd,
                sync::atomic::{AtomicUsize, Ordering},
            };

            fn is_open(fd: RawFd) -> bool {
                unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) >= 0 }
            }

            fn temp_fd(tag: &str) -> OwnedFd {
                static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
                let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "glommio-soundness-{tag}-{}-{seq}",
                    std::process::id()
                ));
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .read(true)
                    .open(&path)
                    .unwrap();
                let _ = std::fs::remove_file(&path);
                OwnedFd::from(file)
            }

            rusty_fork_test! {
                /// Dropping an `Enqueued` owned connect source closes its FD
                /// immediately; a newly opened FD reusing that FD number stays
                /// open after `extract_one_chain` drains the cancelled chain
                /// and releases the trailing `LinkTimeout` slot.
                #[test]
                fn enqueued_connect_drop_closes_fd_and_reused_fd_stays_open() {
                    let fd = temp_fd("enq");
                    let raw = fd.as_raw_fd();
                    let source = connect_source(Some(fd), raw, Some(Duration::from_secs(60)));
                    let mut ring = MockRing::new();
                    let mut map = SourceMap::default();
                    queue_request_into_ring(
                        &mut ring,
                        &source,
                        UringOpDescriptor::Connect,
                        &mut map,
                    );

                    drop(source);
                    assert!(!is_open(raw), "enqueued fd must close immediately on drop");

                    let reuse = temp_fd("enq-reuse");
                    assert_eq!(reuse.as_raw_fd(), raw, "fd number reused");

                    let ops = ring.extract_next_chain(&mut map);
                    assert!(ops.is_empty());
                    assert_eq!(map.occupied(), 0);
                    assert_eq!(map.link_timeout_occupied(), 0);
                    assert!(
                        is_open(reuse.as_raw_fd()),
                        "reused fd must stay open after cancelled chain drains"
                    );
                }

                /// Dropping a `Dispatched` owned connect source keeps its FD
                /// open until `process_one_event` retires its CQE, then closes
                /// it exactly once so a reused FD survives `SourceMap` drop.
                #[test]
                fn dispatched_connect_drop_retains_fd_until_cqe_and_closes_once() {
                    let fd = temp_fd("disp");
                    let raw = fd.as_raw_fd();
                    let source = connect_source(Some(fd), raw, None);
                    let mut ring = MockRing::new();
                    let mut map = SourceMap::default();
                    queue_request_into_ring(
                        &mut ring,
                        &source,
                        UringOpDescriptor::Connect,
                        &mut map,
                    );

                    let ops = ring.extract_next_chain(&mut map);
                    let ud = ops[0].user_data;
                    let _entry = fill_sqe(&ops[0], |_| None, &mut map);

                    drop(source);
                    assert!(is_open(raw), "dispatched fd must stay open until CQE");

                    let map = Rc::new(RefCell::new(map));
                    process_one_event(
                        Some(synthetic_cqe(ud, 0)),
                        |_| None,
                        |_, r| r,
                        map.clone(),
                        0,
                    );
                    assert!(!is_open(raw), "fd must close when CQE retires source");

                    let reuse = temp_fd("disp-reuse");
                    assert_eq!(reuse.as_raw_fd(), raw, "fd number reused");

                    drop(map);
                    assert!(is_open(reuse.as_raw_fd()), "fd must not be closed twice");
                }

                /// After a successful connect CQE, dropping the source without
                /// calling `take_connect_fd` closes the FD once, whereas
                /// calling `take_connect_fd` transfers ownership so dropping
                /// the source leaves the FD open until the taken `OwnedFd`
                /// drops.
                #[test]
                fn completed_connect_untaken_closes_once_and_taken_transfers_ownership() {
                    for take in [false, true] {
                        let fd = temp_fd("done");
                        let raw = fd.as_raw_fd();
                        let source = connect_source(Some(fd), raw, None);
                        let mut ring = MockRing::new();
                        let mut map = SourceMap::default();
                        queue_request_into_ring(
                            &mut ring,
                            &source,
                            UringOpDescriptor::Connect,
                            &mut map,
                        );

                        let ops = ring.extract_next_chain(&mut map);
                        let ud = ops[0].user_data;
                        let _entry = fill_sqe(&ops[0], |_| None, &mut map);

                        let map = Rc::new(RefCell::new(map));
                        process_one_event(
                            Some(synthetic_cqe(ud, 0)),
                            |_| None,
                            |_, r| r,
                            map.clone(),
                            0,
                        );
                        assert!(is_open(raw));

                        let taken = take.then(|| source.take_connect_fd());
                        drop(source);
                        assert_eq!(is_open(raw), take);

                        if !take {
                            let reuse = temp_fd("done-reuse");
                            assert_eq!(reuse.as_raw_fd(), raw, "fd number reused");
                            drop(map);
                            assert!(is_open(reuse.as_raw_fd()), "fd must not be closed twice");
                        } else {
                            drop(map);
                            assert!(is_open(raw), "taken fd must stay open after map drop");
                            drop(taken);
                            assert!(!is_open(raw), "taken fd must close on OwnedFd drop");
                        }
                    }
                }
            }

            /// Calling `take_connect_fd` after a failed connect CQE
            /// (`-ECONNREFUSED`) must panic instead of handing out a failed
            /// socket descriptor.
            #[test]
            #[should_panic(
                expected = "cannot take connect fd from an incomplete or failed connect source"
            )]
            fn take_connect_fd_after_failed_connect_panics() {
                let fd = temp_fd("fail");
                let raw = fd.as_raw_fd();
                let source = connect_source(Some(fd), raw, None);
                let mut ring = MockRing::new();
                let mut map = SourceMap::default();
                queue_request_into_ring(&mut ring, &source, UringOpDescriptor::Connect, &mut map);

                let ops = ring.extract_next_chain(&mut map);
                let ud = ops[0].user_data;
                let _entry = fill_sqe(&ops[0], |_| None, &mut map);

                let map = Rc::new(RefCell::new(map));
                process_one_event(
                    Some(synthetic_cqe(ud, -libc::ECONNREFUSED)),
                    |_| None,
                    |_, r| r,
                    map,
                    0,
                );
                let _ = source.take_connect_fd();
            }
        }
    }

    /// Serializes high-FD `PollMulti` unit tests so running the full `--lib`
    /// suite with many parallel test threads stays safely under a 1024 soft
    /// `RLIMIT_NOFILE` limit.
    static MANY_FD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Creates a connected Unix socket pair whose peer is a standard blocking
    /// `std::os::unix::net::UnixStream` and whose local end is a glommio
    /// [`crate::net::UnixStream`], without any raw-fd `unsafe`.
    fn unix_pair_std_peer() -> (std::os::unix::net::UnixStream, crate::net::UnixStream) {
        let (peer, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        (peer, crate::net::UnixStream::from_std(rx))
    }

    /// Verifies that an inline-polling completion waker (`poll_on_wake`)
    /// invoked while `socket_ring` is mutably borrowed during
    /// `reap_socket_completions()` can arm a fresh `PollMulti` via
    /// `rx_b.read()` and upgrade a stream via `buffered_with()` (querying
    /// `recv_buffers()`) without panicking on a reentrant `RefCell` borrow.
    #[test]
    fn poll_multi_inline_waker_rearms_without_borrow_mut_panic() {
        if !supports_poll_multi() {
            return;
        }
        poll_multi_inline_waker_rearms_helper(crate::RecvBuffers::none());
    }

    /// Regression test (Critical #1): verifies that when `RecvBuffers` is
    /// enabled, an inline completion waker upgrading a stream via
    /// `buffered_with()` (which arms `recv_multi`) while `socket_ring` is
    /// mutably borrowed does not panic with `RefCell already borrowed`.
    #[test]
    fn poll_multi_inline_waker_rearms_with_recv_buffers_without_borrow_mut_panic() {
        if !supports_poll_multi() {
            return;
        }
        poll_multi_inline_waker_rearms_helper(crate::RecvBuffers::exact(64, 4096));
    }

    /// Regression test (Critical #1, runs even with
    /// `GLOMMIO_DISABLE_URING_OPS=POLL_ADD_MULTI`): verifies that an inline
    /// completion waker fired from a `RecvMulti` arrival while `socket_ring`
    /// is mutably borrowed can call `buffered_with()` (arming `recv_multi`) on
    /// another stream without panicking on a reentrant `RefCell` borrow.
    #[test]
    fn recv_multi_inline_waker_buffered_with_without_borrow_mut_panic() {
        use std::{cell::Cell, io::Write};

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(64, 4096))
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            if reactor.sys.recv_buffers().is_none() {
                // Kernel lacks provided-buffer rings.
                return;
            }
            let (mut tx_a, rx_a) = unix_pair_std_peer();
            let (mut tx_b, rx_b) = unix_pair_std_peer();
            let mut rx_a = rx_a.buffered_with(crate::net::Preallocated::new(64));

            let mut init_buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx_a.read(&mut init_buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let stage = Rc::new(Cell::new(0u8));
            let stage_waker = stage.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut buf = [0u8; 16];
                let n = rx_a.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"rm-a");
                let mut rx_b = rx_b.buffered_with(crate::net::Preallocated::new(64));
                stage_waker.set(1);

                let n = rx_b.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"rm-b");
                stage_waker.set(2);
            });

            tx_a.write_all(b"rm-a").unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while stage.get() < 1 {
                assert!(
                    Instant::now() < deadline,
                    "RecvMulti inline waker did not wake on rx_a"
                );
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
                if stage.get() < 1 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            tx_b.write_all(b"rm-b").unwrap();
            while stage.get() < 2 {
                assert!(
                    Instant::now() < deadline,
                    "inline-upgraded RecvMulti rx_b did not wake"
                );
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
                if stage.get() < 2 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
    }

    fn poll_multi_inline_waker_rearms_helper(recv_buffers: crate::RecvBuffers) {
        use std::cell::Cell;

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(recv_buffers)
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (mut tx_a, mut rx_a) = crate::net::UnixStream::pair().unwrap();
            let (mut tx_b, mut rx_b) = crate::net::UnixStream::pair().unwrap();

            let mut init_buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx_a.read(&mut init_buf))
                .await
                .is_none());
            crate::timer::sleep(Duration::from_millis(1)).await;

            let stage = Rc::new(Cell::new(0u8));
            let stage_waker = stage.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut buf = [0u8; 16];
                let n = rx_a.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"go-a");
                let _buffered_a = rx_a.buffered_with(crate::net::Preallocated::new(64));
                stage_waker.set(1);

                let n = rx_b.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"go-b");
                stage_waker.set(2);
            });

            tx_a.write_all(b"go-a").await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while stage.get() < 1 {
                assert!(
                    Instant::now() < deadline,
                    "inline waker did not wake on rx_a"
                );
                let _ = reactor.sys.reap_socket_completions().unwrap();
                if stage.get() < 1 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            tx_b.write_all(b"go-b").await.unwrap();
            while stage.get() < 2 {
                assert!(Instant::now() < deadline, "inline-armed rx_b did not wake");
                let _ = reactor.sys.reap_socket_completions().unwrap();
                if stage.get() < 2 {
                    crate::timer::sleep(Duration::from_millis(1)).await;
                }
            }
        });
    }

    /// Verifies that lazily initializing `socket_ring` from an inline
    /// completion waker mid-`wait_with_after_drain` (when `socket_ring` was
    /// `None` at the start of the pass) flushes and dispatches the newly
    /// queued `PollMulti` SQE within that same single `sys.wait(...)` call,
    /// and that `persistent_in_kernel` returns to 0 once dropped and retired.
    #[test]
    fn lazy_socket_ring_initialized_mid_pass_flushes_and_wakes() {
        use std::{cell::Cell, io::Write};

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            assert!(
                reactor.sys.socket_ring().is_none(),
                "socket_ring must start uninitialized with RecvBuffers::none()"
            );

            let (pipe_r, pipe_w) = nix::unistd::pipe().unwrap();
            let (mut std_tx, std_rx) = std::os::unix::net::UnixStream::pair().unwrap();
            std_rx.set_nonblocking(true).unwrap();
            let poll_src = Rc::new(RefCell::new(Some(Source::new(
                IoRequirements::default(),
                std_rx.as_raw_fd(),
                SourceType::PollMulti(crate::sys::PollMultiState::new()),
                None,
                None,
            ))));
            let mask = ((common_flags() | read_flags()).bits() as u32) | (libc::POLLRDHUP as u32);

            let armed_in_waker = Rc::new(Cell::new(false));
            let armed_clone = armed_in_waker.clone();
            let poll_src_cb = poll_src.clone();
            let reactor_cb = reactor.clone();
            let pipe_src = reactor.read_buffered(pipe_r.as_raw_fd(), u64::MAX, 4, None);

            let mut pf = std::fs::File::from(pipe_w);
            pf.write_all(b"pipe").unwrap();

            crate::test_utils::poll_on_wake(async move {
                let n = pipe_src.collect_rw().await.unwrap();
                assert_eq!(n, 4);
                let src_ref = poll_src_cb.borrow();
                reactor_cb
                    .sys
                    .poll_ready_multi(src_ref.as_ref().unwrap(), mask);
                armed_clone.set(true);
            });

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            assert!(
                armed_in_waker.get(),
                "inline waker on main_ring pipe read did not run"
            );
            assert!(
                poll_src
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .is_dispatched_poll_multi(),
                "PollMulti queued mid-wait must be Dispatched within that same sys.wait pass"
            );
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            std_tx.write_all(b"lazy").unwrap();
            let _ = reactor.sys.reap_socket_completions().unwrap();
            let ready_gen = match &*poll_src.borrow().as_ref().unwrap().source_type() {
                SourceType::PollMulti(state) => state.ready_gen,
                _ => unreachable!(),
            };
            assert!(ready_gen > 0, "dispatched PollMulti must observe arrival");

            let flush_queue = poll_src
                .borrow()
                .as_ref()
                .unwrap()
                .dispatched_queue()
                .unwrap();
            let _ = poll_src.borrow_mut().take();
            reactor.sys.flush_cancellations_for(&flush_queue);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                0,
                "persistent_in_kernel must return to 0 after cancellation retires"
            );
        });
    }

    /// Regression test (High #2): when an inline completion waker drops >40
    /// `PollMulti` streams during `reap_socket_completions` on `DEFER_TASKRUN`,
    /// chunked submission + reaping must avoid Linux's `io_run_local_work`
    /// 40-completion cap so every dropped stream releases `req->file` and
    /// delivers immediate EOF to all 80 peers while the executor stays alive.
    #[test]
    fn poll_multi_inline_waker_batch_drop_80_delivers_all_eofs() {
        let _fd_guard = MANY_FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::{
            cell::Cell,
            io::{Read, Write},
        };

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let peers = ex.run(async {
            let reactor = crate::executor().reactor();
            let (mut std_tx0, mut rx0) = unix_pair_std_peer();
            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx0.read(&mut buf))
                .await
                .is_none());

            let mut peers = Vec::with_capacity(80);
            let mut rxs = Vec::with_capacity(80);
            for _ in 0..80 {
                let (ptx, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                peers.push(ptx);
                rxs.push(rx);
            }
            crate::timer::sleep(Duration::from_millis(1)).await;

            let dropped = Rc::new(Cell::new(false));
            let dropped_cb = dropped.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut b = [0u8; 16];
                let n = rx0.read(&mut b).await.unwrap();
                assert_eq!(&b[..n], b"drop80");
                drop(rxs);
                dropped_cb.set(true);
            });

            std_tx0.write_all(b"drop80").unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !dropped.get() {
                assert!(Instant::now() < deadline, "inline waker did not run");
                let _ = reactor.sys.reap_socket_completions().unwrap();
                if !dropped.get() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }

            let sock = reactor.sys.socket_ring().unwrap().borrow();
            assert!(sock.submission_queue.borrow().cancellations.is_empty());
            assert_eq!(sock.persistent_in_kernel, 0);
            peers
        });

        for (i, mut peer) in peers.into_iter().enumerate() {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            let n = peer
                .read(&mut b)
                .unwrap_or_else(|e| panic!("peer {i} hung instead of seeing immediate EOF: {e}"));
            assert_eq!(n, 0);
        }
        drop(ex);
    }

    /// Regression test (High #3a): overflowing `main_ring`'s 64-entry CQ
    /// (`ring_depth(32)`) while `PollMulti` runs on the `main_ring` fallback
    /// must drain `cq_overflow_list` on non-sleeping passes without starving
    /// live sockets or leaking `in_kernel` / `persistent_in_kernel`.
    #[test]
    fn poll_multi_main_ring_fallback_cq_overflow_drains_without_starvation() {
        use std::io::Write;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(32)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            reactor.sys.socket_ring_disabled.set(true);

            let mut buf = [0u8; 16];
            let (mut live_tx, mut live_rx) = unix_pair_std_peer();
            assert!(futures_lite::future::poll_once(live_rx.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.sys.main_ring.borrow().persistent_in_kernel, 1);

            // Submit 80 nops directly on main_ring without reaping CQEs to
            // force a genuine CQ overflow on the 64-entry CQ ring.
            let _nops: Vec<_> = (0..80).map(|_| reactor.nop()).collect();
            {
                let mut main_ring = reactor.sys.main_ring.borrow_mut();
                while !main_ring.submission_queue.borrow().submissions.is_empty() {
                    let _ = main_ring.consume_submission_queue().unwrap();
                }
                assert!(
                    main_ring.has_cq_overflow(),
                    "80 unreaped nops on ring_depth(32) must overflow main_ring CQ"
                );
            }
            live_tx.write_all(b"alive").unwrap();

            // Non-sleeping pass must drain the full CQ overflow and surface live_rx.
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            {
                let mut main_ring = reactor.sys.main_ring.borrow_mut();
                assert!(
                    !main_ring.has_cq_overflow(),
                    "main_ring cq_overflow must be cleared by non-sleeping pass"
                );
                // Linux may retire a multishot poll without MORE on CQ overflow,
                // leaving persistent_in_kernel at either 0 or 1, never leaked > 1.
                assert!(main_ring.persistent_in_kernel <= 1);
            }

            let n = futures_lite::future::poll_once(live_rx.read(&mut buf))
                .await
                .expect("live socket must not starve behind main_ring CQ overflow")
                .unwrap();
            assert_eq!(&buf[..n], b"alive");

            // Confirm live_rx re-arms cleanly if the kernel retired it on overflow.
            assert!(futures_lite::future::poll_once(live_rx.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.sys.main_ring.borrow().persistent_in_kernel, 1);

            drop(live_rx);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let main_ring = reactor.sys.main_ring.borrow();
            assert_eq!(main_ring.persistent_in_kernel, 0);
            assert_eq!(main_ring.in_kernel, 0);
        });
    }

    /// Regression test (High #3b): overflowing `socket_ring`'s CQ (regardless
    /// of whether it is 64-entry default or 8,192-entry `setup_cqsize`) sets
    /// `IORING_SQ_CQ_OVERFLOW`; `can_sleep()` must return `false` while
    /// `cq_overflow()` is set so `wait(may_sleep = true)` drains overflow
    /// without spuriously entering `sleep_unless_woken` and surfaces live
    /// `PollMulti` sockets.
    #[test]
    fn poll_multi_socket_ring_cq_overflow_does_not_spuriously_sleep() {
        use std::io::Write;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(32)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let mut buf = [0u8; 16];
            let (mut live_tx, mut live_rx) = unix_pair_std_peer();
            assert!(futures_lite::future::poll_once(live_rx.read(&mut buf))
                .await
                .is_none());

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            // Push `cq_cap + 64` Nop SQEs directly onto `socket_ring` without
            // reaping CQEs so we force a genuine `IORING_SQ_CQ_OVERFLOW` using
            // zero extra socket FDs even when `setup_cqsize(8192)` is active.
            let cq_cap = reactor
                .sys
                .socket_ring()
                .unwrap()
                .borrow_mut()
                .ring
                .completion()
                .capacity();
            let sock_queue = Rc::clone(&reactor.sys.socket_ring.get().unwrap().queue);
            let mut nops = Vec::with_capacity(cq_cap + 64);
            for _ in 0..(cq_cap + 64) {
                let src = Source::new(IoRequirements::default(), -1, SourceType::Noop, None, None);
                queue_request_into_queue(
                    Rc::clone(&sock_queue),
                    &src,
                    UringOpDescriptor::Nop,
                    &mut reactor.sys.source_map.borrow_mut(),
                );
                nops.push(src);
            }
            {
                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                while !sock.submission_queue.borrow().submissions.is_empty() {
                    let _ = sock.consume_submission_queue().unwrap();
                }
                assert!(
                    sock.has_cq_overflow(),
                    "{} unreaped nops on socket_ring (cq_cap={cq_cap}) must overflow CQ",
                    cq_cap + 64
                );
                assert!(
                    !sock.can_sleep(),
                    "socket_ring with CQ overflow must report can_sleep() == false"
                );
            }

            live_tx.write_all(b"live").unwrap();
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(2)), None, true, 0, || 0)
                .unwrap();
            assert!(
                !slept,
                "wait must not sleep while draining socket_ring CQ overflow"
            );
            {
                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                assert!(!sock.has_cq_overflow());
            }
            let n = futures_lite::future::poll_once(live_rx.read(&mut buf))
                .await
                .expect("live socket must be ready after overflow drain")
                .unwrap();
            assert_eq!(&buf[..n], b"live");

            drop(nops);
            drop(live_rx);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let sock = reactor.sys.socket_ring().unwrap().borrow();
            assert_eq!(sock.persistent_in_kernel, 0);
            assert_eq!(sock.in_kernel, 0);
        });
    }

    /// Regression test (High #4a): when `wait_with_after_drain`'s pre-sleep
    /// `sock_ring` reap runs an inline completion waker that drops another
    /// `PollMulti` stream, the queued cancellation must be flushed before
    /// returning so `peer_b` observes immediate EOF while the executor stays
    /// alive. Uses `RecvBuffers::exact(...)` (`DEFER_TASKRUN` without
    /// `TASKRUN_FLAG`) so the arrival is not reaped by the top-of-pass
    /// `flush_pending_taskrun()` and must reach the pre-sleep drain.
    #[test]
    fn wait_pre_sleep_sock_ring_reap_flushes_inline_waker_cancellations() {
        use std::{
            cell::Cell,
            io::{Read, Write},
        };

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 4096))
            .make()
            .unwrap();
        let mut peer_b = ex.run(async {
            let reactor = crate::executor().reactor();
            let (mut peer_a, mut rx_a) = unix_pair_std_peer();
            let (peer_b, mut rx_b) = unix_pair_std_peer();

            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx_a.read(&mut buf))
                .await
                .is_none());
            assert!(futures_lite::future::poll_once(rx_b.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            {
                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                assert!(
                    !sock.taskrun_flag || !sock.cooperative,
                    "RecvBuffers socket_ring must not enable TASKRUN_FLAG alongside DEFER_TASKRUN"
                );
                assert_eq!(sock.waiting_kernel_collection(), 0);
            }

            let ran = Rc::new(Cell::new(false));
            let ran_cb = ran.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut b = [0u8; 16];
                let n = rx_a.read(&mut b).await.unwrap();
                assert_eq!(&b[..n], b"wake-a");
                drop(rx_b);
                ran_cb.set(true);
            });

            // Write after the earlier wait so on DEFER_TASKRUN without
            // TASKRUN_FLAG the arrival stays deferred past top-of-pass
            // flush_pending_taskrun() and runs in wait(may_sleep = true)'s
            // pre-sleep sock_ring reap.
            peer_a.write_all(b"wake-a").unwrap();
            let slept = reactor
                .sys
                .wait(
                    || None,
                    Some(Duration::from_millis(50)),
                    None,
                    true,
                    0,
                    || 0,
                )
                .unwrap();
            assert!(!slept);
            assert!(
                ran.get(),
                "pre-sleep sock_ring reap inline waker did not run"
            );
            assert!(reactor
                .sys
                .socket_ring()
                .unwrap()
                .borrow()
                .submission_queue
                .borrow()
                .cancellations
                .is_empty());
            peer_b
        });

        peer_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut b = [0u8; 8];
        let n = peer_b
            .read(&mut b)
            .expect("peer_b must observe immediate EOF after pre-sleep inline drop");
        assert_eq!(n, 0);
        drop(ex);
    }

    /// Regression test (High #4b): on the `main_ring` fallback (`socket_ring`
    /// latched `None`), an inline completion waker dropping another `PollMulti`
    /// stream during `poll_io` must have its cancellation flushed before
    /// `poll_io` returns.
    #[test]
    fn main_ring_fallback_flushes_inline_waker_cancellations() {
        use std::{
            cell::Cell,
            io::{Read, Write},
        };

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let mut peer_b = ex.run(async {
            let reactor = crate::executor().reactor();
            reactor.sys.socket_ring_disabled.set(true);

            let (mut peer_a, mut rx_a) = unix_pair_std_peer();
            let (peer_b, mut rx_b) = unix_pair_std_peer();

            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx_a.read(&mut buf))
                .await
                .is_none());
            assert!(futures_lite::future::poll_once(rx_b.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let ran = Rc::new(Cell::new(false));
            let ran_cb = ran.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut b = [0u8; 16];
                let n = rx_a.read(&mut b).await.unwrap();
                assert_eq!(&b[..n], b"main-a");
                drop(rx_b);
                ran_cb.set(true);
            });

            peer_a.write_all(b"main-a").unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !ran.get() {
                assert!(Instant::now() < deadline);
                let mut woke = 0;
                reactor.sys.poll_io(&mut woke).unwrap();
                if !ran.get() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(reactor
                .sys
                .main_ring
                .borrow()
                .submission_queue
                .borrow()
                .cancellations
                .is_empty());
            peer_b
        });

        peer_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut b = [0u8; 8];
        let n = peer_b
            .read(&mut b)
            .expect("peer_b must observe immediate EOF after main_ring inline drop");
        assert_eq!(n, 0);
        drop(ex);
    }

    /// Regression test (High #5): transient `EINTR`, `EBUSY`, and `EAGAIN`
    /// during `submit_sqes()` inside `flush_pending_cancellations_on_ring`
    /// must retry rather than stranding the `AsyncCancel` SQE — both on
    /// synchronous descriptor transfer (`into_raw_fd()`) and on
    /// `LocalExecutor::run` exit flush after a stream drop.
    #[test]
    fn poll_multi_drop_retries_eintr_on_cancel_submit() {
        use std::io::Read;
        use std::os::unix::io::IntoRawFd;

        if !supports_poll_multi() {
            return;
        }

        for errno in [libc::EINTR, libc::EBUSY, libc::EAGAIN] {
            // Part 1: synchronous `into_raw_fd()` flush retries transient submit errors.
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(crate::RecvBuffers::none())
                .make()
                .unwrap();
            let (addr_tx, addr_rx) = std::sync::mpsc::channel();
            let peer = std::thread::spawn(move || {
                let addr = addr_rx.recv().unwrap();
                let mut client = std::net::TcpStream::connect(addr).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut b = [0u8; 8];
                let n = client.read(&mut b).unwrap_or_else(|e| {
                    panic!("into_raw_fd peer hung after errno {errno} retry: {e}")
                });
                assert_eq!(n, 0);
            });
            let raw_fd = ex.run(async {
                let reactor = crate::executor().reactor();
                let listener = crate::net::TcpListener::bind("127.0.0.1:0").unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let mut stream = listener.accept().await.unwrap();

                let mut buf = [0u8; 16];
                assert!(futures_lite::future::poll_once(stream.read(&mut buf))
                    .await
                    .is_none());
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();

                sys::test_support::fail_next_submit("socket", errno);
                let raw_fd = stream.into_raw_fd();

                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                assert!(sock.submission_queue.borrow().cancellations.is_empty());
                assert_eq!(
                    sock.waiting_kernel_submission(),
                    0,
                    "AsyncCancel SQE must not remain stranded after into_raw_fd errno {errno}"
                );
                raw_fd
            });
            // Closing raw_fd while `ex` stays alive must deliver immediate FIN.
            nix::unistd::close(raw_fd).unwrap();
            peer.join().unwrap();
            drop(ex);

            // Part 2: `LocalExecutor::run` exit flush after lazy `Drop` retries transient errors.
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(crate::RecvBuffers::none())
                .make()
                .unwrap();
            let mut peer = ex.run(async {
                let reactor = crate::executor().reactor();
                let (peer, mut rx) = unix_pair_std_peer();

                let mut buf = [0u8; 16];
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();

                let enters_before_drop = reactor.sys.socket_ring().unwrap().borrow().enter_count;
                sys::test_support::fail_next_submit("socket", errno);
                drop(rx);
                assert_eq!(
                    reactor.sys.socket_ring().unwrap().borrow().enter_count,
                    enters_before_drop,
                    "Drop must queue AsyncCancel lazily without entering kernel synchronously"
                );
                peer
            });

            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            let n = peer.read(&mut b).unwrap_or_else(|e| {
                panic!("run-exit flush peer hung after errno {errno} retry: {e}")
            });
            assert_eq!(n, 0);
            drop(ex);
        }
    }

    /// Regression test: if stream B fell back to `main_ring` after a transient
    /// `socket_ring` setup failure and stream A later runs on `socket_ring`, a
    /// late inline completion waker on `socket_ring` dropping stream B must
    /// still flush `main_ring` cancellations before `wait` returns.
    #[test]
    fn socket_ring_inline_waker_drop_of_main_ring_stream_flushes_main_ring() {
        use std::{
            cell::Cell,
            io::{Read, Write},
        };

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let mut peer_b = ex.run(async {
            let reactor = crate::executor().reactor();
            let (peer_b, mut rx_b) = unix_pair_std_peer();
            let (mut peer_a, mut rx_a) = unix_pair_std_peer();

            let mut buf = [0u8; 16];
            sys::test_support::fail_next_ring_setup(libc::EMFILE);
            assert!(futures_lite::future::poll_once(rx_b.read(&mut buf))
                .await
                .is_none());
            assert!(reactor.sys.socket_ring().is_none());

            assert!(futures_lite::future::poll_once(rx_a.read(&mut buf))
                .await
                .is_none());
            assert!(reactor.sys.socket_ring().is_some());

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.sys.main_ring.borrow().persistent_in_kernel, 1);
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            let ran = Rc::new(Cell::new(false));
            let ran_cb = ran.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut b = [0u8; 16];
                let n = rx_a.read(&mut b).await.unwrap();
                assert_eq!(&b[..n], b"drop-main");
                drop(rx_b);
                ran_cb.set(true);
            });

            peer_a.write_all(b"drop-main").unwrap();
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(ran.get(), "socket_ring inline waker did not run");
            assert!(reactor
                .sys
                .main_ring
                .borrow()
                .submission_queue
                .borrow()
                .cancellations
                .is_empty());
            assert_eq!(
                reactor.sys.main_ring.borrow().persistent_in_kernel,
                0,
                "main_ring PollMulti dropped from socket_ring inline waker must flush before wait returns"
            );
            peer_b
        });

        peer_b
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut b = [0u8; 8];
        let n = peer_b
            .read(&mut b)
            .expect("peer_b must observe immediate EOF after cross-ring inline drop");
        assert_eq!(n, 0);
        drop(ex);
    }

    /// Regression test (Medium #8): on a `Preallocated` buffered stream with
    /// `RecvBuffers::none()`, a large direct read arms `PollMulti`; if a later
    /// small read observes EOF via `poll_fill` -> `poll_read_speculative`,
    /// `PollMulti` must be disarmed immediately rather than staying armed until
    /// drop.
    #[test]
    fn preallocated_poll_fill_eof_disarms_poll_multi() {
        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (peer, rx) = unix_pair_std_peer();
            let mut buffered = rx.buffered_with(crate::net::Preallocated::new(64));

            let mut large = [0u8; 128];
            assert!(futures_lite::future::poll_once(buffered.read(&mut large))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            drop(peer);
            let mut small = [0u8; 8];
            let n = buffered.read(&mut small).await.unwrap();
            assert_eq!(n, 0);

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                0,
                "PollMulti must be disarmed on poll_fill EOF before buffered stream drops"
            );
            drop(buffered);
        });
    }

    /// Guard test (Low #4a): when `sleep_unless_woken`'s remote-channel drain
    /// returns `0` after queuing new submissions (for example via a dropped
    /// task), `has_unsubmitted_work` must skip `link_rings_and_sleep` and
    /// dispatch the queued work immediately instead of sleeping indefinitely.
    #[test]
    fn sleep_unless_woken_skips_link_rings_when_drain_queues_work() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let queued_nop = RefCell::new(None);
            let start = Instant::now();
            let slept = reactor
                .sys
                .wait(
                    || None,
                    Some(Duration::from_secs(5)),
                    None,
                    true,
                    0,
                    || {
                        let mut slot = queued_nop.borrow_mut();
                        if slot.is_none() {
                            *slot = Some(reactor.nop());
                        }
                        0
                    },
                )
                .unwrap();
            assert!(slept, "wait entered sleep_unless_woken closure");
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "has_unsubmitted_work must skip link_rings_and_sleep instead of waiting 5s"
            );
            assert!(
                queued_nop.borrow().as_ref().unwrap().result().is_some(),
                "queued nop must be submitted and reaped before wait returns"
            );
        });
    }

    /// Guard test (Low #4b): idle `PollMulti` sockets on the `main_ring`
    /// fallback must be excluded from throughput-preemption depth accounting
    /// so opening `ring_depth` sockets does not arm the throughput timer.
    #[test]
    fn main_ring_persistent_poll_multi_does_not_arm_throughput_timer() {
        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(32)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            reactor.sys.socket_ring_disabled.set(true);

            let depth = reactor.sys.ring_depth();
            let mut pairs = Vec::with_capacity(depth);
            let mut buf = [0u8; 8];
            for _ in 0..depth {
                let (ptx, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                pairs.push((ptx, rx));
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.sys.main_ring.borrow().persistent_in_kernel, depth);

            // Second pass with all `depth` PollMulti requests in_kernel must
            // NOT arm the throughput preemption timer.
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let armed = reactor.sys.throughput_preemption_timeout_src.take();
            assert!(
                armed.is_none(),
                "main_ring persistent PollMulti sockets must not arm throughput preemption timer"
            );
            drop(pairs);
        });
    }

    /// Regression test (H1): when an inline completion waker fires during
    /// `wait_with_after_drain`'s top-of-pass `consume_rings!(sock_ring)`
    /// (`may_sleep = false`) and drops 80 `PollMulti` streams, the subsequent
    /// `flush_cancellations!(sock_ring)` must chunk below `DEFER_CANCEL_CHUNK`
    /// so Linux's `io_run_local_work` cap never strands the last 40 cancels.
    #[test]
    fn wait_top_of_pass_inline_waker_batch_drop_80_delivers_all_eofs() {
        let _fd_guard = MANY_FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::{
            cell::Cell,
            io::{Read, Write},
        };

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let peers = ex.run(async {
            let reactor = crate::executor().reactor();
            let (mut peer0, mut rx0) = unix_pair_std_peer();
            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx0.read(&mut buf))
                .await
                .is_none());

            let mut peers = Vec::with_capacity(80);
            let mut rxs = Vec::with_capacity(80);
            for _ in 0..80 {
                let (p, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                peers.push(p);
                rxs.push(rx);
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let dropped = Rc::new(Cell::new(false));
            let dropped_cb = dropped.clone();
            crate::test_utils::poll_on_wake(async move {
                let mut b = [0u8; 16];
                let n = rx0.read(&mut b).await.unwrap();
                assert_eq!(&b[..n], b"top80");
                drop(rxs);
                dropped_cb.set(true);
            });

            peer0.write_all(b"top80").unwrap();
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(dropped.get(), "top-of-pass inline waker did not run");
            let sock = reactor.sys.socket_ring().unwrap().borrow();
            assert!(sock.submission_queue.borrow().cancellations.is_empty());
            assert_eq!(sock.persistent_in_kernel, 0);
            peers
        });

        for (i, mut peer) in peers.into_iter().enumerate() {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            let n = peer
                .read(&mut b)
                .unwrap_or_else(|e| panic!("peer {i} hung instead of seeing immediate EOF: {e}"));
            assert_eq!(n, 0);
        }
        drop(ex);
    }

    /// Regression test (M1): dropping 200 dispatched `PollMulti` streams in a
    /// single task turn alongside 8 live `PollMulti` streams at default
    /// `ring_depth(128)` must reap CQEs with deferred wakers before overflowing
    /// the 256-entry CQ, so all 8/8 live multishots remain armed and all 200
    /// dropped peers observe immediate EOF.
    #[test]
    fn poll_multi_drop_burst_does_not_overflow_cq_or_kill_live_multishots() {
        let _fd_guard = MANY_FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::{Read, Write};

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let dropped_peers = ex.run(async {
            let reactor = crate::executor().reactor();
            let mut buf = [0u8; 16];

            let mut live_pairs = Vec::with_capacity(8);
            for _ in 0..8 {
                let (p, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                live_pairs.push((p, rx));
            }

            let mut victim_peers = Vec::with_capacity(200);
            let mut victim_rxs = Vec::with_capacity(200);
            for _ in 0..200 {
                let (p, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                victim_peers.push(p);
                victim_rxs.push(rx);
            }

            while !reactor
                .sys
                .socket_ring()
                .unwrap()
                .borrow()
                .submission_queue
                .borrow()
                .submissions
                .is_empty()
            {
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
            }
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                208
            );

            let enters_before_drop = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            drop(victim_rxs);
            {
                let sock = reactor.sys.socket_ring().unwrap().borrow();
                assert_eq!(
                    sock.enter_count, enters_before_drop,
                    "dropping 200 PollMulti streams must queue cancels lazily with zero io_uring_enter calls"
                );
                assert_eq!(
                    sock.submission_queue.borrow().cancellations.len(),
                    200,
                    "all 200 cancellations must be queued for batched flush on next pass"
                );
            }

            for (peer, _rx) in &mut live_pairs {
                peer.write_all(b"k").unwrap();
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            {
                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                assert!(
                    !sock.has_cq_overflow(),
                    "batched 200-drop flush must not overflow socket_ring CQ"
                );
                assert!(sock.submission_queue.borrow().cancellations.is_empty());
                assert_eq!(
                    sock.persistent_in_kernel, 8,
                    "all 8 live PollMulti streams must remain armed after a 200-drop burst"
                );
            }

            for (_peer, mut rx) in live_pairs {
                let n = futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .expect("live PollMulti reader must resolve immediately")
                    .unwrap();
                assert_eq!(&buf[..n], b"k");
                drop(rx);
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                0
            );
            victim_peers
        });

        for (i, mut peer) in dropped_peers.into_iter().enumerate() {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            let n = peer
                .read(&mut b)
                .unwrap_or_else(|e| panic!("dropped peer {i} did not observe immediate EOF: {e}"));
            assert_eq!(n, 0);
        }
        drop(ex);
    }

    /// Regression test (M2): releasing `PollMulti` on EOF or `Preallocated`
    /// `poll_fill` buffer lend must not issue a synchronous `io_uring_enter`,
    /// while dropping the stream right before `LocalExecutor::run` exits
    /// flushes the pending cancellation on `run()` exit for immediate EOF.
    #[test]
    fn poll_multi_eof_and_preallocated_lend_do_not_flush_synchronously() {
        use std::io::Read;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let (mut peer1, mut peer2) = ex.run(async {
            let reactor = crate::executor().reactor();
            let (peer1, rx1) = unix_pair_std_peer();
            let mut buffered1 = rx1.buffered_with(crate::net::Preallocated::new(64));

            let mut large = [0u8; 128];
            assert!(futures_lite::future::poll_once(buffered1.read(&mut large))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            let enters_before_lend = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            let mut small = [0u8; 8];
            assert!(futures_lite::future::poll_once(buffered1.read(&mut small))
                .await
                .is_none());
            let enters_after_lend = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            assert_eq!(
                enters_after_lend, enters_before_lend,
                "Preallocated poll_fill lend must release PollMulti lazily with zero enters"
            );
            assert!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .submission_queue
                    .borrow()
                    .has_cancellations(),
                "Preallocated poll_fill lend must queue PollMulti cancellation"
            );

            // Dropping immediately before any reactor pass must still flush
            // both the lazily released PollMulti and the in-flight recv_into.
            drop(buffered1);

            // Also verify on a second stream that driving a single reactor pass
            // while the buffered receive stays pending retires the old
            // PollMulti before the stream drops.
            let (peer2, rx2) = unix_pair_std_peer();
            let mut buffered2 = rx2.buffered_with(crate::net::Preallocated::new(64));
            assert!(futures_lite::future::poll_once(buffered2.read(&mut large))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                1
            );

            let enters_before_lend2 = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            assert!(futures_lite::future::poll_once(buffered2.read(&mut small))
                .await
                .is_none());
            assert_eq!(
                reactor.sys.socket_ring().unwrap().borrow().enter_count,
                enters_before_lend2,
                "Preallocated poll_fill lend must not enter kernel synchronously"
            );
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                0,
                "old PollMulti must retire on the reactor pass while buffered receive is still pending"
            );
            drop(buffered2);
            (peer1, peer2)
        });

        for peer in [&mut peer1, &mut peer2] {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            assert_eq!(
                peer.read(&mut b)
                    .expect("peer must see immediate EOF after drop following lazy release"),
                0
            );
        }
        drop(ex);
    }

    /// Regression test (M3): on `RecvBuffers::none()`, an idle parked
    /// `PollMulti` socket uses `DEFER_TASKRUN | TASKRUN_FLAG` (`PollSocket`),
    /// so non-sleeping reactor passes with no arrivals pay zero `io_uring_enter`
    /// syscalls on `socket_ring`.
    #[test]
    fn idle_poll_multi_socket_makes_zero_socket_ring_enters_on_idle_passes() {
        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (_peer, mut rx) = unix_pair_std_peer();
            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let has_taskrun_flag = reactor.sys.socket_ring().unwrap().borrow().taskrun_flag;
            if !has_taskrun_flag {
                // Kernel lacks TASKRUN_FLAG (pre-5.19).
                return;
            }
            let enters_before = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            for _ in 0..100 {
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
            }
            let enters_after = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            assert_eq!(
                enters_after, enters_before,
                "idle PollMulti socket must make zero socket_ring io_uring_enter calls across 100 passes"
            );
            drop(rx);
        });
    }

    /// Regression test (T2): dropping 12 dispatched `PollMulti` streams at
    /// `ring_depth(2)` (2-entry SQ, 4-entry CQ) alongside 2 live streams must
    /// cancel cleanly, deliver immediate EOF to all 12 peers, and keep both
    /// live streams healthy.
    #[test]
    fn poll_multi_ring_depth_2_drop_burst_cancels_cleanly() {
        use std::io::{Read, Write};

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(2)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        let dropped_peers = ex.run(async {
            let reactor = crate::executor().reactor();
            let mut buf = [0u8; 16];

            let mut live_pairs = Vec::with_capacity(2);
            for _ in 0..2 {
                let (p, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                live_pairs.push((p, rx));
            }
            let mut victim_peers = Vec::with_capacity(12);
            let mut victim_rxs = Vec::with_capacity(12);
            for _ in 0..12 {
                let (p, mut rx) = unix_pair_std_peer();
                assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .is_none());
                victim_peers.push(p);
                victim_rxs.push(rx);
            }

            while !reactor
                .sys
                .socket_ring()
                .unwrap()
                .borrow()
                .submission_queue
                .borrow()
                .submissions
                .is_empty()
            {
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
            }
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                14
            );

            drop(victim_rxs);

            for (p, _rx) in &mut live_pairs {
                p.write_all(b"d2").unwrap();
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            for (_p, mut rx) in live_pairs {
                let n = futures_lite::future::poll_once(rx.read(&mut buf))
                    .await
                    .expect("live reader at ring_depth(2) must resolve")
                    .unwrap();
                assert_eq!(&buf[..n], b"d2");
                drop(rx);
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let sock = reactor.sys.socket_ring().unwrap().borrow();
            assert_eq!(sock.persistent_in_kernel, 0);
            assert_eq!(sock.in_kernel, 0);
            victim_peers
        });

        for (i, mut peer) in dropped_peers.into_iter().enumerate() {
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            let n = peer
                .read(&mut b)
                .unwrap_or_else(|e| panic!("ring_depth(2) peer {i} hung instead of EOF: {e}"));
            assert_eq!(n, 0);
        }
        drop(ex);
    }

    /// Regression test (L5): dropping a `Preallocated` buffered stream while a
    /// completion-based `recv_into` (`rx_source`) is dispatched on `main_ring`,
    /// or dropping a `RecvBuffers` stream while `RecvMulti` (`rx_multi`) is
    /// dispatched on `socket_ring`, right before `LocalExecutor::run` exits
    /// must flush its queued cancellation on `run()` exit so the peer observes
    /// immediate EOF while the executor stays alive.
    #[test]
    fn buffered_recv_into_and_recv_multi_drop_deliver_immediate_eof() {
        use std::io::Read;

        for recv_buffers in [
            crate::RecvBuffers::none(),
            crate::RecvBuffers::exact(32, 4096),
        ] {
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(recv_buffers)
                .make()
                .unwrap();
            let mut peer = ex.run(async {
                let reactor = crate::executor().reactor();
                let (peer, rx) = unix_pair_std_peer();
                let mut buffered = rx.buffered_with(crate::net::Preallocated::new(64));
                let mut small = [0u8; 8];
                assert!(futures_lite::future::poll_once(buffered.read(&mut small))
                    .await
                    .is_none());
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
                drop(buffered);
                peer
            });

            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let mut b = [0u8; 8];
            assert_eq!(
                peer.read(&mut b)
                    .expect("peer must observe immediate EOF after buffered stream drop"),
                0
            );
            drop(ex);
        }
    }

    /// Regression test (Round 2 Blocking #1): on a busy executor
    /// (`may_sleep = false`), Linux's `io_run_local_work` caps a single
    /// `io_uring_enter(GETEVENTS)` at 20/40 completions. Both `PollSocket`
    /// (`DEFER_TASKRUN | TASKRUN_FLAG`) and `Socket` (`RecvBuffers`,
    /// `DEFER_TASKRUN` without `TASKRUN_FLAG`) must loop draining task work
    /// so 256 simultaneously ready `PollMulti` sockets ALL wake in ONE single
    /// non-sleeping reactor pass.
    #[test]
    fn poll_multi_busy_executor_wakes_256_ready_sockets_in_single_pass() {
        let _fd_guard = MANY_FD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::Write;

        if !supports_poll_multi() {
            return;
        }

        for recv_buffers in [
            crate::RecvBuffers::none(),
            crate::RecvBuffers::exact(512, 64),
        ] {
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(recv_buffers)
                .make()
                .unwrap();
            ex.run(async {
                let reactor = crate::executor().reactor();
                let mut pairs = Vec::with_capacity(256);
                let mut buf = [0u8; 8];
                for _ in 0..256 {
                    let (peer, mut rx) = unix_pair_std_peer();
                    assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                        .await
                        .is_none());
                    pairs.push((peer, rx));
                }
                while !reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .submission_queue
                    .borrow()
                    .submissions
                    .is_empty()
                {
                    reactor
                        .sys
                        .wait(|| None, None, None, false, 0, || 0)
                        .unwrap();
                }
                assert_eq!(
                    reactor
                        .sys
                        .socket_ring()
                        .unwrap()
                        .borrow()
                        .persistent_in_kernel,
                    256
                );

                for (peer, _rx) in &mut pairs {
                    peer.write_all(b"w").unwrap();
                }

                // ONE single non-sleeping pass must wake all 256 ready sockets.
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();

                let mut ready = 0usize;
                for (_peer, mut rx) in pairs {
                    if let Some(Ok(n)) = futures_lite::future::poll_once(rx.read(&mut buf)).await {
                        assert_eq!(&buf[..n], b"w");
                        ready += 1;
                    }
                    drop(rx);
                }
                assert_eq!(
                    ready, 256,
                    "all 256 ready PollMulti sockets must wake in a single busy pass (got {ready})"
                );

                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
                let sock = reactor.sys.socket_ring().unwrap().borrow();
                assert_eq!(sock.persistent_in_kernel, 0);
                assert_eq!(sock.in_kernel, 0);
            });
        }
    }

    /// Regression test (Round 2 Blocking #2): socket rings (`PollSocket` and
    /// `Socket`) request at least `SOCKET_RING_MIN_CQ_ENTRIES` (8,192) CQ
    /// entries so Linux sizes `ctx->cancel_table` with 32x more hash buckets
    /// and avoids O(K) `close(fd)` scans when thousands of sockets stay open.
    #[test]
    fn socket_ring_enlarged_cq_for_cancel_table() {
        if !supports_poll_multi() {
            return;
        }

        // Lazy PollSocket ring (RecvBuffers::none()).
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (_peer, mut rx) = unix_pair_std_peer();
            let mut buf = [0u8; 8];
            assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                .await
                .is_none());
            let cq_cap = reactor
                .sys
                .socket_ring()
                .unwrap()
                .borrow_mut()
                .ring
                .completion()
                .capacity();
            assert!(cq_cap >= 8192, "PollSocket CQ capacity {cq_cap} < 8192");
            drop(rx);
        });

        // Eager Socket ring (RecvBuffers::exact(...)).
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(16, 4096))
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            if let Some(sock) = reactor.sys.socket_ring() {
                let cq_cap = sock.borrow_mut().ring.completion().capacity();
                assert!(cq_cap >= 8192, "Socket CQ capacity {cq_cap} < 8192");
            }
        });
    }

    /// Regression test (Round 2 Item #4): once every socket on a lazily
    /// created `socket_ring` has closed and retired, `socket_ring.is_idle()`
    /// becomes `true` and subsequent non-sleeping passes, `poll_io` calls, and
    /// real kernel sleeps bypass `socket_ring` completely (zero `socket_ring`
    /// enters; sleeps link directly on `main_ring`), while opening a new
    /// socket afterwards re-activates `socket_ring` cleanly.
    #[test]
    fn idle_socket_ring_bypassed_after_closing_all_sockets() {
        use std::io::Write;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let (_peer, mut rx) = unix_pair_std_peer();
            let mut buf = [0u8; 16];
            assert!(futures_lite::future::poll_once(rx.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.socket_ring().unwrap().borrow_mut().is_idle());

            drop(rx);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            {
                let mut sock = reactor.sys.socket_ring().unwrap().borrow_mut();
                assert!(
                    sock.is_idle(),
                    "socket_ring must report is_idle() once all sockets have closed and retired"
                );
            }

            let sock_enters_before = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            let main_enters_before = reactor.sys.main_ring.borrow().enter_count;
            let lat_enters_before = reactor.sys.latency_ring.borrow().enter_count;

            for _ in 0..20 {
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
            }
            for _ in 0..10 {
                let mut woke = 0;
                reactor.sys.poll_io(&mut woke).unwrap();
            }
            for _ in 0..5 {
                let slept = reactor
                    .sys
                    .wait(
                        || None,
                        Some(Duration::from_millis(1)),
                        None,
                        true,
                        0,
                        || 0,
                    )
                    .unwrap();
                assert!(slept, "idle wait must enter kernel sleep");
            }

            assert_eq!(
                reactor.sys.socket_ring().unwrap().borrow().enter_count,
                sock_enters_before,
                "idle socket_ring must make zero io_uring_enter calls across passes, poll_io, and sleeps"
            );
            assert_eq!(
                reactor.sys.main_ring.borrow().enter_count,
                main_enters_before,
                "idle main_ring must make zero io_uring_enter calls during direct latency_ring sleeps"
            );
            assert!(
                reactor.sys.latency_ring.borrow().enter_count >= lat_enters_before + 5,
                "sleeps with idle main_ring and socket_ring must run directly on latency_ring"
            );

            // Re-activating socket_ring with a new PollMulti socket works cleanly.
            let (mut peer2, mut rx2) = unix_pair_std_peer();
            assert!(futures_lite::future::poll_once(rx2.read(&mut buf))
                .await
                .is_none());
            assert!(!reactor.sys.socket_ring().unwrap().borrow_mut().is_idle());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            peer2.write_all(b"reopen").unwrap();
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let n = futures_lite::future::poll_once(rx2.read(&mut buf))
                .await
                .expect("re-activated socket_ring PollMulti must wake")
                .unwrap();
            assert_eq!(&buf[..n], b"reopen");
            drop(rx2);
        });
    }

    /// Regression test (Round 2 Item #3 / #5): small cancellation batches
    /// (`<= DEFER_CANCEL_COALESCE_MAX`) queued by lazy stream drops coalesce
    /// into the SQ with new `PollMulti` submissions on the next pass so
    /// close+accept churn pays one `io_uring_enter` instead of two.
    #[test]
    fn poll_multi_drop_coalesces_small_cancel_batch_with_submission() {
        use std::io::Read;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let mut buf = [0u8; 8];
            let (mut peer1, mut rx1) = unix_pair_std_peer();
            let (_peer2, mut rx2) = unix_pair_std_peer();
            assert!(futures_lite::future::poll_once(rx1.read(&mut buf))
                .await
                .is_none());
            assert!(futures_lite::future::poll_once(rx2.read(&mut buf))
                .await
                .is_none());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                2
            );

            let enters_before = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            // Drop rx1 (queues 1 cancel, 0 enters) and arm rx3 (queues 1 submission).
            drop(rx1);
            let (_peer3, mut rx3) = unix_pair_std_peer();
            assert!(futures_lite::future::poll_once(rx3.read(&mut buf))
                .await
                .is_none());
            assert_eq!(
                reactor.sys.socket_ring().unwrap().borrow().enter_count,
                enters_before,
                "neither Drop nor queueing a new PollMulti may enter the kernel synchronously"
            );

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let enters_after = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            assert_eq!(
                enters_after - enters_before,
                1,
                "coalesced 1 cancel + 1 PollMulti submission must pay exactly 1 io_uring_enter"
            );
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .unwrap()
                    .borrow()
                    .persistent_in_kernel,
                2
            );

            peer1
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            assert_eq!(
                peer1
                    .read(&mut buf)
                    .expect("peer1 must see immediate EOF after pass"),
                0
            );
            drop(rx2);
            drop(rx3);
        });
    }

    /// Regression test: when `main_ring` and `socket_ring` have zero in-flight
    /// operations, parking sleeps directly on `latency_ring` without entering
    /// `main_ring` or `socket_ring`, and wakes on both `user_timer` and
    /// cross-thread `eventfd` notifications.
    #[test]
    fn direct_latency_ring_sleep_skips_main_and_socket_ring_enters() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 4096))
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let main_before = reactor.sys.main_ring.borrow().enter_count;
            let sock_before = reactor
                .sys
                .socket_ring()
                .map(|ring| ring.borrow().enter_count);

            let start = Instant::now();
            let slept = reactor
                .sys
                .wait(
                    || None,
                    Some(Duration::from_millis(15)),
                    None,
                    true,
                    0,
                    || 0,
                )
                .unwrap();
            assert!(slept);
            assert!(start.elapsed() >= Duration::from_millis(15));
            assert_eq!(
                reactor.sys.main_ring.borrow().enter_count,
                main_before,
                "idle direct latency_ring timer sleep must not enter main_ring"
            );
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .map(|ring| ring.borrow().enter_count),
                sock_before,
                "idle direct latency_ring timer sleep must not enter socket_ring"
            );

            assert!(
                reactor.sys.eventfd_src.is_installed().unwrap(),
                "eventfd_src must be installed before the second direct park"
            );
            let notifier = reactor.sys.notifier.clone();
            let waker_thread = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                notifier.notify(true);
            });
            let eventfd_start = Instant::now();
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(5)), None, true, 0, || 0)
                .unwrap();
            let eventfd_elapsed = eventfd_start.elapsed();
            waker_thread.join().unwrap();
            assert!(slept);
            assert!(
                !reactor.sys.eventfd_src.is_installed().unwrap(),
                "direct latency_ring park must be ended by reaping the eventfd read"
            );
            assert!(
                eventfd_elapsed < Duration::from_secs(2),
                "direct latency_ring eventfd wake took {eventfd_elapsed:?}, expected well under the 5s fallback timer"
            );
            assert_eq!(
                reactor.sys.main_ring.borrow().enter_count,
                main_before,
                "idle direct latency_ring eventfd sleep must not enter main_ring"
            );
            assert_eq!(
                reactor
                    .sys
                    .socket_ring()
                    .map(|ring| ring.borrow().enter_count),
                sock_before,
                "idle direct latency_ring eventfd sleep must not enter socket_ring"
            );
        });
    }

    /// Design guard: selective ring linking covers every `(main_busy, sock_busy)`
    /// combination when `socket_ring` is present, skipping idle rings without
    /// missing completions on active rings.
    #[test]
    fn selective_ring_linking_covers_all_four_busy_combinations() {
        use std::os::fd::AsRawFd as _;

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::exact(8, 256))
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            if reactor.sys.socket_ring().is_none() {
                return;
            }

            // (main_busy = true, sock_busy = false): sleeps in main_ring
            // watching only latency_ring, zero socket_ring enters.
            let (pipe_r, pipe_w) = nix::unistd::pipe().unwrap();
            let read_src = reactor.read_buffered(pipe_r.as_raw_fd(), u64::MAX, 4, None);
            read_src.add_waiter_single(std::task::Waker::noop());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(read_src.result().is_none());

            let sock_before = reactor.sys.socket_ring().unwrap().borrow().enter_count;
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                let mut f = std::fs::File::from(pipe_w);
                std::io::Write::write_all(&mut f, b"main").unwrap();
            });
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(5)), None, true, 0, || 0)
                .unwrap();
            writer.join().unwrap();
            assert!(slept);
            assert_eq!(read_src.result().unwrap().unwrap(), 4);
            assert_eq!(
                reactor.sys.socket_ring().unwrap().borrow().enter_count,
                sock_before,
                "main-only busy sleep must not enter idle socket_ring"
            );
            drop(pipe_r);

            // (main_busy = false, sock_busy = true): sleeps in socket_ring
            // watching only latency_ring, zero main_ring enters.
            let (mut sock_w, sock_r) = std::os::unix::net::UnixStream::pair().unwrap();
            let recv_src = reactor.recv_multi(sock_r.as_raw_fd(), usize::MAX).unwrap();
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            let main_before = reactor.sys.main_ring.borrow().enter_count;
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                std::io::Write::write_all(&mut sock_w, b"sock").unwrap();
                sock_w
            });
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(5)), None, true, 0, || 0)
                .unwrap();
            let sock_w = writer.join().unwrap();
            assert!(slept);
            assert_eq!(
                reactor.sys.main_ring.borrow().enter_count,
                main_before,
                "socket-only busy sleep must not enter idle main_ring"
            );
            let (ready, _) = arrivals(&recv_src);
            assert_eq!(ready.concat(), b"sock");

            // (main_busy = true, sock_busy = true): sleeps in socket_ring
            // watching both main_ring and latency_ring, wakes on main_ring I/O.
            let (pipe2_r, pipe2_w) = nix::unistd::pipe().unwrap();
            let read2_src = reactor.read_buffered(pipe2_r.as_raw_fd(), u64::MAX, 4, None);
            read2_src.add_waiter_single(std::task::Waker::noop());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(read2_src.result().is_none());

            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                let mut f = std::fs::File::from(pipe2_w);
                std::io::Write::write_all(&mut f, b"both").unwrap();
            });
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(5)), None, true, 0, || 0)
                .unwrap();
            writer.join().unwrap();
            assert!(slept);
            assert_eq!(read2_src.result().unwrap().unwrap(), 4);

            drop(pipe2_r);
            drop(recv_src);
            drop(sock_w);
            drop(sock_r);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
        });
    }

    /// Regression test: `install_eventfd_if_latency` skips rearming `eventfd`
    /// when no `Latency::Matters` queue exists, arms immediately when a
    /// latency queue is registered mid-slice, and `should_arm_throughput`
    /// reinstalls `eventfd` before submitting the throughput preemption timer.
    #[test]
    fn deferred_eventfd_reinstall_respects_latency_queues_and_throughput_preempt() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(8)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.eventfd_src.is_installed().unwrap());

            let lat_before = reactor.sys.latency_ring.borrow().enter_count;
            reactor.install_eventfd_if_latency();
            assert!(
                !reactor.sys.eventfd_src.is_installed().unwrap(),
                "must not eagerly reinstall eventfd without Latency::Matters queues"
            );
            assert_eq!(reactor.sys.latency_ring.borrow().enter_count, lat_before);

            // Creating a Latency::Matters queue transitions has_latency_queues
            // false -> true and must arm eventfd immediately.
            let lat_tq = crate::executor().create_task_queue(
                crate::Shares::default(),
                crate::Latency::Matters(Duration::from_millis(5)),
                "lat",
            );
            assert!(
                reactor.sys.eventfd_src.is_installed().unwrap(),
                "inform_latency_queues(true) must install eventfd immediately"
            );

            // With a latency queue active, install_eventfd_if_latency reinstalls.
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.eventfd_src.is_installed().unwrap());
            reactor.install_eventfd_if_latency();
            assert!(reactor.sys.eventfd_src.is_installed().unwrap());

            crate::executor().remove_task_queue(lat_tq).unwrap();

            // Even without latency queues, arming throughput preemption must
            // ensure eventfd_src is installed before submitting the linked write.
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.eventfd_src.is_installed().unwrap());

            let depth = reactor.sys.ring_depth();
            let mut timers = Vec::with_capacity(depth);
            for _ in 0..depth {
                let timer = Source::new(
                    IoRequirements::default(),
                    -1,
                    SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_secs(60)), 0),
                    None,
                    None,
                );
                let op = match &*timer.source_type() {
                    SourceType::Timeout(ts, events) => {
                        UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                    }
                    _ => unreachable!(),
                };
                queue_request_into_ring(
                    &mut *reactor.sys.main_ring.borrow_mut(),
                    &timer,
                    op,
                    &mut reactor.sys.source_map.borrow_mut(),
                );
                timers.push(timer);
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(
                reactor.sys.eventfd_src.is_installed().unwrap(),
                "throughput preemption must install eventfd_src"
            );
            drop(timers);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
        });
    }

    /// Regression & guard test for lazy preemption timers:
    /// 1. Short slices arm with zero `latency_ring` syscalls and expire cleanly.
    /// 2. An unobserved expired lazy deadline is discarded and refreshed on the
    ///    next `wait` pass instead of leaking into the next slice.
    /// 3. Injected `EBUSY` on promotion keeps the userspace lazy deadline armed
    ///    so preemption is never lost.
    /// 4. Promotion succeeds once kernel submission succeeds and triggers
    ///    preemption via the kernel timeout.
    /// 5. `tighten_preempt_timer` shrinks an active lazy deadline in place.
    #[test]
    fn lazy_preempt_expires_promotes_handles_ebusy_and_tightens() {
        let reactor = bare_reactor();

        // 1. Short slice expires in userspace with zero latency_ring enters.
        let lat_before = reactor.latency_ring.borrow().enter_count;
        reactor
            .wait(
                || Some(Duration::from_millis(5)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        assert_eq!(reactor.latency_ring.borrow().enter_count, lat_before);
        assert!(reactor.lazy_preempt_deadline.get().is_some());
        assert!(!reactor.check_lazy_preempt());
        std::thread::sleep(Duration::from_millis(8));
        assert!(reactor.check_lazy_preempt());
        assert!(reactor.lazy_preempt_expired.get());

        // 2. Unobserved expiry across wait is discarded and rearmed fresh.
        reactor
            .wait(
                || Some(Duration::from_millis(5)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        let expired_deadline = reactor.lazy_preempt_deadline.get().unwrap();
        std::thread::sleep(Duration::from_millis(8));
        reactor
            .wait(
                || Some(Duration::from_millis(5)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        let refreshed_deadline = reactor.lazy_preempt_deadline.get().unwrap();
        assert!(
            refreshed_deadline > expired_deadline,
            "expired lazy deadline was kept across wait instead of rearmed"
        );
        assert!(!reactor.check_lazy_preempt());

        // 3. Promotion while latency_ring is borrowed is a safe no-op, and
        // EBUSY on promotion keeps lazy_preempt_deadline active without
        // leaking or queueing duplicate timeouts on subsequent polls.
        let baseline_in_kernel = reactor.latency_ring.borrow().in_kernel();
        let baseline_occupied = reactor.source_map.borrow().occupied();
        reactor
            .wait(
                || Some(Duration::from_millis(50)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        for _ in 0..(Reactor::LAZY_PREEMPT_PROMOTE_CHECKS - 1) {
            assert!(!reactor.check_lazy_preempt());
        }
        {
            let _lat_borrow = reactor.latency_ring.borrow_mut();
            assert!(!reactor.check_lazy_preempt());
        }
        {
            let _sm_borrow = reactor.source_map.borrow_mut();
            assert!(!reactor.check_lazy_preempt());
        }
        assert!(
            reactor.lazy_preempt_deadline.get().is_some(),
            "borrowed latency_ring or source_map must defer promotion without dropping lazy deadline"
        );
        sys::test_support::fail_next_submit("latency", libc::EBUSY);
        assert!(!reactor.check_lazy_preempt());
        assert!(
            reactor.lazy_preempt_deadline.get().is_some(),
            "failed promotion must keep lazy_preempt_deadline armed"
        );
        assert!(reactor.latency_preemption_timeout_src.take().is_none());
        let occupied_after_ebusy = reactor.source_map.borrow().occupied();
        for _ in 0..50 {
            assert!(!reactor.check_lazy_preempt());
        }
        assert_eq!(
            reactor.source_map.borrow().occupied(),
            occupied_after_ebusy,
            "repeated polls after failed promotion must not leak duplicate timeouts"
        );

        // 4. After wait flushes the pending latency SQE and its cancel,
        // in_kernel and SourceMap occupancy return to baseline and a fresh
        // slice promotes cleanly into a kernel IORING_OP_TIMEOUT.
        reactor
            .wait(
                || Some(Duration::from_millis(100)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        assert_eq!(
            reactor.latency_ring.borrow().in_kernel(),
            baseline_in_kernel
        );
        assert_eq!(reactor.source_map.borrow().occupied(), baseline_occupied);
        for _ in 0..Reactor::LAZY_PREEMPT_PROMOTE_CHECKS {
            assert!(!reactor.check_lazy_preempt());
        }
        assert!(reactor.lazy_preempt_deadline.get().is_none());
        let promoted = reactor.latency_preemption_timeout_src.take();
        assert!(
            promoted.is_some(),
            "promotion must arm kernel latency_preemption_timeout_src"
        );
        reactor.latency_preemption_timeout_src.set(promoted);

        // 5. tighten_preempt_timer shrinks an active lazy deadline in place
        // without overwriting latency_preemption_armed_for, so a subsequent
        // non-sleeping pass with a sub-1ms latency queue rearms a kernel timer.
        reactor
            .wait(|| Some(Duration::from_secs(10)), None, None, false, 0, || 0)
            .unwrap();
        let long_deadline = reactor.lazy_preempt_deadline.get().unwrap();
        let lat_before_tighten = reactor.latency_ring.borrow().enter_count;
        reactor
            .tighten_preempt_timer(Duration::from_millis(5))
            .unwrap();
        assert_eq!(
            reactor.latency_ring.borrow().enter_count,
            lat_before_tighten,
            "tightening a lazy preempt deadline needs no kernel submit"
        );
        let tightened = reactor.lazy_preempt_deadline.get().unwrap();
        assert!(tightened < long_deadline);
        assert_eq!(
            reactor.latency_preemption_armed_for.get(),
            Some(Duration::from_secs(10))
        );
        assert_eq!(reactor.latency_preemption_fires_by.get(), Some(tightened));
        std::thread::sleep(Duration::from_millis(8));
        assert!(reactor.check_lazy_preempt());

        reactor
            .wait(|| Some(Duration::from_secs(10)), None, None, false, 0, || 0)
            .unwrap();
        reactor
            .tighten_preempt_timer(Duration::from_micros(500))
            .unwrap();
        reactor
            .wait(
                || Some(Duration::from_micros(500)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        assert!(
            reactor.lazy_preempt_deadline.get().is_none(),
            "sub-1ms slice after tighten must switch to a kernel preempt timer"
        );
        assert!(reactor
            .latency_preemption_timeout_src
            .take()
            .is_some_and(|s| {
                reactor.latency_preemption_timeout_src.set(Some(s));
                true
            }));
    }

    /// Regression test: rearming a lazy preempt timer must drop
    /// and cancel any previously held kernel preempt timer or early-woken
    /// `user_timer`, maintaining strict mutual exclusion between
    /// `latency_preemption_timeout_src` and `lazy_preempt_deadline`.
    #[test]
    fn lazy_rearm_cancels_prior_kernel_preempt_and_user_timers() {
        let reactor = bare_reactor();

        // Trace A: promoted 100ms kernel timer replaced by a 5ms lazy timer
        // when `wanted` narrows mid-pass.
        let requested = Cell::new(Duration::from_millis(100));
        reactor
            .wait(|| Some(requested.get()), None, None, false, 0, || 0)
            .unwrap();
        for _ in 0..Reactor::LAZY_PREEMPT_PROMOTE_CHECKS {
            assert!(!reactor.check_lazy_preempt());
        }
        assert!(reactor
            .latency_preemption_timeout_src
            .take()
            .is_some_and(|s| {
                reactor.latency_preemption_timeout_src.set(Some(s));
                true
            }));

        reactor
            .wait_with_after_drain(
                || Some(requested.get()),
                || None,
                None,
                false,
                true,
                0,
                || 0,
                |_| requested.set(Duration::from_millis(5)),
            )
            .unwrap();
        assert!(
            reactor.latency_preemption_timeout_src.take().is_none(),
            "lazy rearm must drop the old 100ms kernel preempt timer"
        );
        assert!(reactor.lazy_preempt_deadline.get().is_some());
        assert_eq!(
            reactor.latency_preemption_armed_for.get(),
            Some(Duration::from_millis(5))
        );

        // Trace B: early wake from a park carrying a 60s `user_timer` with a
        // 10ms preempt slice must drop the 60s kernel timer before arming the
        // 10ms lazy timer.
        let notifier = reactor.notifier.clone();
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            notifier.notify(true);
        });
        let slept = reactor
            .wait(
                || Some(Duration::from_millis(10)),
                Some(Duration::from_secs(60)),
                None,
                true,
                0,
                || 0,
            )
            .unwrap();
        waker.join().unwrap();
        assert!(slept);
        assert!(
            reactor.latency_preemption_timeout_src.take().is_none(),
            "lazy rearm after early park wake must drop the 60s user_timer"
        );
        assert!(reactor.lazy_preempt_deadline.get().is_some());
        assert_eq!(
            reactor.latency_preemption_armed_for.get(),
            Some(Duration::from_millis(10))
        );
    }

    /// Regression test: when `has_latency_queues == false` and a
    /// stale write sits in the kernel `eventfd` counter while `eventfd_src` is
    /// uninstalled, arming throughput preemption must leave `eventfd_src`
    /// reinstalled after `consume_rings!` reaps the stale completion.
    #[test]
    fn throughput_preemption_reinstalls_eventfd_after_stale_counter_reap() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(8)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.eventfd_src.is_installed().unwrap());

            // Simulate a stale eventfd write arriving while eventfd_src is uninstalled.
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());

            let depth = reactor.sys.ring_depth();
            let mut timers = Vec::with_capacity(depth);
            for _ in 0..depth {
                let timer = Source::new(
                    IoRequirements::default(),
                    -1,
                    SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_secs(60)), 0),
                    None,
                    None,
                );
                let op = match &*timer.source_type() {
                    SourceType::Timeout(ts, events) => {
                        UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                    }
                    _ => unreachable!(),
                };
                queue_request_into_ring(
                    &mut *reactor.sys.main_ring.borrow_mut(),
                    &timer,
                    op,
                    &mut reactor.sys.source_map.borrow_mut(),
                );
                timers.push(timer);
            }
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(
                reactor.sys.eventfd_src.is_installed().unwrap(),
                "eventfd_src must be reinstalled after reaping stale eventfd counter under throughput preemption"
            );
            drop(timers);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
        });
    }

    /// Regression test: when `direct_lat_sleep` defers submitting
    /// `eventfd_src` and `user_timer` on `latency_ring`, and `drain()` returns
    /// `0` after submitting an operation directly onto `main_ring` (flipping
    /// `main_busy` from `false` to `true`), `wait` must flush `latency_ring`
    /// before linking `main_ring` so the `user_timer` fires on time.
    #[test]
    fn direct_lat_sleep_flushes_lat_sqes_when_drain_makes_main_ring_busy() {
        use std::os::fd::AsRawFd as _;

        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
                .recv_buffers(crate::RecvBuffers::none())
                .make()
                .unwrap();
            ex.run(async {
                let reactor = crate::executor().reactor();
                sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
                assert!(!reactor.sys.eventfd_src.is_installed().unwrap());

                let (pipe_r, _pipe_w) = nix::unistd::pipe().unwrap();
                let pending_read = RefCell::new(None);
                let slept = reactor
                    .sys
                    .wait(
                        || None,
                        Some(Duration::from_millis(20)),
                        None,
                        true,
                        0,
                        || {
                            let mut slot = pending_read.borrow_mut();
                            if slot.is_none() {
                                let src =
                                    reactor.read_buffered(pipe_r.as_raw_fd(), u64::MAX, 4, None);
                                src.add_waiter_single(std::task::Waker::noop());
                                let mut main = reactor.sys.main_ring.borrow_mut();
                                let _ = main.consume_submission_queue();
                                *slot = Some(src);
                            }
                            0
                        },
                    )
                    .unwrap();
                assert!(slept);
                drop(pending_read);
                drop(pipe_r);
                reactor
                    .sys
                    .wait(|| None, None, None, false, 0, || 0)
                    .unwrap();
            });
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("linked sleep hung because latency_ring user_timer was never submitted");
        worker.join().unwrap();
    }

    /// Regression test: an unobserved expired lazy preempt timer must
    /// not make `preempt_timer_pending()` return `true` during a pass's initial
    /// drain, which would otherwise suppress `hasten_latency_timer` deferral.
    #[test]
    fn unobserved_expired_lazy_preempt_does_not_suppress_hasten_latency_timer() {
        let reactor = bare_reactor();
        reactor
            .wait(
                || Some(Duration::from_millis(5)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(8));
        assert!(!reactor.lazy_preempt_expired.get());
        assert!(
            !reactor.preempt_timer_pending(),
            "expired lazy preempt deadline must not report pending"
        );

        let _lat_borrow = reactor.latency_ring.borrow_mut();
        reactor
            .hasten_latency_timer(Instant::now() + Duration::from_millis(20))
            .unwrap();
        assert!(
            reactor.take_deferred_latency_timer(),
            "hasten_latency_timer must defer instead of trusting an expired lazy preempt timer"
        );
    }

    /// Regression test: when `eventfd_src` is already installed and an
    /// unrelated SQE sits unsubmitted in `latency_ring` (for example after an
    /// `EBUSY` failure during lazy preempt promotion), `should_arm_throughput`
    /// must flush `latency_ring` first so throughput preemption is not skipped
    /// for the slice.
    #[test]
    fn throughput_preemption_arms_after_flushing_stuck_latency_sqe() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(8)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            reactor.sys.install_eventfd();
            assert!(reactor.sys.eventfd_src.is_installed().unwrap());

            reactor
                .sys
                .wait(
                    || Some(Duration::from_millis(50)),
                    None,
                    None,
                    false,
                    0,
                    || 0,
                )
                .unwrap();
            for _ in 0..(Reactor::LAZY_PREEMPT_PROMOTE_CHECKS - 1) {
                assert!(!reactor.sys.check_lazy_preempt());
            }
            sys::test_support::fail_next_submit("latency", libc::EBUSY);
            assert!(!reactor.sys.check_lazy_preempt());
            assert_eq!(
                reactor
                    .sys
                    .latency_ring
                    .borrow_mut()
                    .waiting_kernel_submission(),
                1
            );

            let depth = reactor.sys.ring_depth();
            let mut timers = Vec::with_capacity(depth);
            for _ in 0..depth {
                let timer = Source::new(
                    IoRequirements::default(),
                    -1,
                    SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_secs(60)), 0),
                    None,
                    None,
                );
                let op = match &*timer.source_type() {
                    SourceType::Timeout(ts, events) => {
                        UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                    }
                    _ => unreachable!(),
                };
                queue_request_into_ring(
                    &mut *reactor.sys.main_ring.borrow_mut(),
                    &timer,
                    op,
                    &mut reactor.sys.source_map.borrow_mut(),
                );
                timers.push(timer);
            }

            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let armed = reactor.sys.throughput_preemption_timeout_src.take();
            assert!(
                armed.is_some(),
                "throughput preemption must arm after flushing a stuck latency_ring SQE"
            );
            reactor.sys.throughput_preemption_timeout_src.set(armed);

            drop(timers);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
        });
    }

    /// Regression test: deferred `eventfd` and `user_timer` SQEs queued on
    /// `latency_ring` for direct sleep are flushed cleanly when `sleep_direct`
    /// returns `EINTR` or when `drain()` abandons the park.
    #[test]
    fn direct_lat_sleep_flushes_deferred_sqes_on_eintr_and_abandoned_park() {
        let reactor = bare_reactor();

        // Case A: EINTR on sleep_direct with uninstalled eventfd.
        sys::write_eventfd(reactor.notifier.eventfd_fd());
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert!(!reactor.eventfd_src.is_installed().unwrap());

        sys::test_support::fail_next_submit("latency", libc::EINTR);
        let slept = reactor
            .wait(|| None, Some(Duration::from_secs(60)), None, true, 0, || 0)
            .unwrap();
        assert!(!slept);
        assert!(reactor.eventfd_src.is_installed().unwrap());
        assert_eq!(
            reactor
                .latency_ring
                .borrow_mut()
                .waiting_kernel_submission(),
            0,
            "deferred SQEs must be flushed after sleep_direct EINTR"
        );

        // Case B: abandoned park (drain() > 0) with uninstalled eventfd.
        sys::write_eventfd(reactor.notifier.eventfd_fd());
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert!(!reactor.eventfd_src.is_installed().unwrap());

        let slept = reactor
            .wait(|| None, Some(Duration::from_secs(60)), None, true, 0, || 1)
            .unwrap();
        assert!(slept);
        assert!(reactor.eventfd_src.is_installed().unwrap());
        assert_eq!(
            reactor
                .latency_ring
                .borrow_mut()
                .waiting_kernel_submission(),
            0,
            "deferred SQEs must be flushed after an abandoned direct park"
        );
    }

    /// Regression test: when `used_direct_sleep` wakes on a `latency_ring`
    /// completion (`SockRecv`) whose inline waker lazily initializes
    /// `socket_ring` and queues a `PollMulti` submission, `wait` must flush
    /// `socket_ring` immediately before returning (matching the linked-sleep
    /// path) without entering idle `main_ring`.
    #[test]
    fn direct_lat_sleep_inline_waker_lazy_socket_ring_init_flushes_immediately() {
        use std::os::fd::AsRawFd as _;

        if !supports_poll_multi() {
            return;
        }

        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            assert!(reactor.sys.socket_ring().is_none());

            let (dgram_tx, dgram_rx) = std::os::unix::net::UnixDatagram::pair().unwrap();
            let (_sock_tx, sock_rx) = std::os::unix::net::UnixStream::pair().unwrap();
            sock_rx.set_nonblocking(true).unwrap();

            let poll_src = Rc::new(RefCell::new(Some(Source::new(
                IoRequirements::default(),
                sock_rx.as_raw_fd(),
                SourceType::PollMulti(crate::sys::PollMultiState::new()),
                None,
                None,
            ))));
            let mask = ((common_flags() | read_flags()).bits() as u32) | (libc::POLLRDHUP as u32);
            let armed_in_waker = Rc::new(Cell::new(false));
            let armed_clone = armed_in_waker.clone();
            let poll_src_cb = poll_src.clone();
            let reactor_cb = reactor.clone();

            let recv_src = reactor.recv(dgram_rx.as_raw_fd(), 4, MsgFlags::empty());
            crate::test_utils::poll_on_wake(async move {
                let n = recv_src.collect_rw().await.unwrap();
                assert_eq!(n, 4);
                let src_ref = poll_src_cb.borrow();
                reactor_cb
                    .sys
                    .poll_ready_multi(src_ref.as_ref().unwrap(), mask);
                armed_clone.set(true);
            });

            // Dispatch SockRecv onto latency_ring while main_ring stays idle.
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(reactor.sys.main_ring.borrow().in_kernel(), 0);
            assert!(reactor.sys.socket_ring().is_none());
            let main_before = reactor.sys.main_ring.borrow().enter_count;

            let sender = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                dgram_tx.send(b"ping").unwrap();
            });
            let slept = reactor
                .sys
                .wait(|| None, Some(Duration::from_secs(5)), None, true, 0, || 0)
                .unwrap();
            sender.join().unwrap();

            assert!(slept);
            assert!(
                armed_in_waker.get(),
                "inline waker on direct-sleep latency_ring SockRecv did not run"
            );
            assert_eq!(
                reactor.sys.main_ring.borrow().enter_count,
                main_before,
                "direct latency_ring sleep must not enter idle main_ring"
            );
            let sock_ring = reactor
                .sys
                .socket_ring()
                .expect("inline waker must have lazily initialized socket_ring");
            assert!(
                sock_ring
                    .borrow_mut()
                    .submission_queue()
                    .borrow()
                    .submissions
                    .is_empty(),
                "newly initialized socket_ring submissions must be flushed before wait returns"
            );
            assert_eq!(
                sock_ring.borrow().in_kernel(),
                1,
                "PollAddMulti armed by direct-sleep inline waker must be dispatched immediately"
            );

            drop(poll_src.borrow_mut().take());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert_eq!(sock_ring.borrow().persistent_in_kernel, 0);
        });
    }

    /// Regression test: promoting a lazy preemption timer submits an absolute
    /// `CLOCK_MONOTONIC` `IORING_OP_TIMEOUT | IORING_TIMEOUT_ABS` so deschedules
    /// before submission do not push the deadline out, and an already-past
    /// absolute timestamp fires immediately.
    #[test]
    fn lazy_preempt_abs_promotion_preserves_original_deadline() {
        let reactor = bare_reactor();

        // 1. An already-past absolute monotonic timestamp fires immediately.
        let ts = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).unwrap();
        let mono_now = Duration::new(ts.tv_sec() as u64, ts.tv_nsec() as u32);
        let past = mono_now.saturating_sub(Duration::from_millis(5));
        let src = reactor
            .latency_ring
            .borrow_mut()
            .try_submit_timeout_direct_abs(past)
            .expect("past absolute timeout must submit cleanly");
        let start = Instant::now();
        while reactor.preempt_status().is_empty() && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !reactor.preempt_status().is_empty(),
            "past absolute timeout must fire immediately"
        );
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
        assert_eq!(
            src.result().unwrap().unwrap_err().raw_os_error(),
            Some(libc::ETIME),
            "past absolute timeout must complete with ETIME, not EINVAL"
        );
        drop(src);

        // 2. Mid-slice promotion fires at the original deadline, not a full
        // fresh slice later.
        reactor
            .wait(
                || Some(Duration::from_millis(30)),
                None,
                None,
                false,
                0,
                || 0,
            )
            .unwrap();
        let original_deadline = reactor.lazy_preempt_deadline.get().unwrap();
        std::thread::sleep(Duration::from_millis(15));
        for _ in 0..Reactor::LAZY_PREEMPT_PROMOTE_CHECKS {
            assert!(!reactor.check_lazy_preempt());
        }
        assert!(reactor.lazy_preempt_deadline.get().is_none());
        let promoted = reactor.latency_preemption_timeout_src.take();
        assert!(promoted.is_some());
        reactor.latency_preemption_timeout_src.set(promoted);

        let wait_start = Instant::now();
        while reactor.preempt_status().is_empty() && wait_start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !reactor.preempt_status().is_empty(),
            "promoted absolute timeout did not fire"
        );
        assert!(
            Instant::now()
                >= original_deadline
                    .checked_sub(Duration::from_millis(2))
                    .unwrap(),
            "promoted absolute timeout fired well before original deadline"
        );
        assert!(
            wait_start.elapsed() < Duration::from_millis(250),
            "promoted absolute timeout took unexpectedly long"
        );
        reactor.wait(|| None, None, None, false, 0, || 0).unwrap();
    }

    /// Regression test: throughput preemption tracks whether the `eventfd` read
    /// SQE itself has been submitted to the kernel rather than requiring every
    /// unrelated `latency_ring` SQE to have flushed, and refuses to arm when
    /// `eventfd` submission itself hits transient `EBUSY`.
    #[test]
    fn throughput_preemption_tracks_eventfd_submission_independently_of_other_sqes() {
        let ex = crate::LocalExecutorBuilder::new(crate::Placement::Unbound)
            .ring_depth(8)
            .recv_buffers(crate::RecvBuffers::none())
            .make()
            .unwrap();
        ex.run(async {
            let reactor = crate::executor().reactor();
            let depth = reactor.sys.ring_depth();
            let queue_depth_timers = || {
                let mut timers = Vec::with_capacity(depth);
                for _ in 0..depth {
                    let timer = Source::new(
                        IoRequirements::default(),
                        -1,
                        SourceType::Timeout(TimeoutSpec::from_duration(Duration::from_secs(60)), 0),
                        None,
                        None,
                    );
                    let op = match &*timer.source_type() {
                        SourceType::Timeout(ts, events) => {
                            UringOpDescriptor::Timeout(ts.as_raw_ptr(), *events)
                        }
                        _ => unreachable!(),
                    };
                    queue_request_into_ring(
                        &mut *reactor.sys.main_ring.borrow_mut(),
                        &timer,
                        op,
                        &mut reactor.sys.source_map.borrow_mut(),
                    );
                    timers.push(timer);
                }
                timers
            };

            // Case 1: eventfd is already submitted, an unrelated SQE sits in
            // latency_ring's SQ, and latency_ring flush hits transient EBUSY.
            // Throughput preemption must still arm because eventfd is in kernel.
            reactor.sys.install_eventfd();
            assert!(reactor
                .sys
                .latency_ring
                .borrow()
                .is_eventfd_submitted(&reactor.sys.eventfd_src));
            reactor
                .sys
                .wait(
                    || Some(Duration::from_millis(50)),
                    None,
                    None,
                    false,
                    0,
                    || 0,
                )
                .unwrap();
            for _ in 0..(Reactor::LAZY_PREEMPT_PROMOTE_CHECKS - 1) {
                assert!(!reactor.sys.check_lazy_preempt());
            }
            sys::test_support::fail_next_submit("latency", libc::EBUSY);
            assert!(!reactor.sys.check_lazy_preempt());
            assert_eq!(
                reactor
                    .sys
                    .latency_ring
                    .borrow_mut()
                    .waiting_kernel_submission(),
                1
            );

            let timers = queue_depth_timers();
            sys::test_support::fail_next_submit("latency", libc::EBUSY);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let armed = reactor.sys.throughput_preemption_timeout_src.take();
            assert!(
                armed.is_some(),
                "throughput preemption must arm when eventfd is already submitted even if an unrelated latency SQE hits EBUSY"
            );
            reactor.sys.throughput_preemption_timeout_src.set(armed);
            drop(timers);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();

            // Case 2: eventfd is NOT installed and its install_eventfd submit
            // hits transient EBUSY. Throughput preemption must NOT arm until
            // the eventfd read SQE is actually submitted.
            sys::write_eventfd(reactor.sys.notifier.eventfd_fd());
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            assert!(!reactor.sys.eventfd_src.is_installed().unwrap());

            let timers = queue_depth_timers();
            sys::test_support::fail_next_submit("latency", libc::EBUSY);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let armed = reactor.sys.throughput_preemption_timeout_src.take();
            assert!(
                armed.is_none(),
                "throughput preemption must not arm when eventfd install failed to submit"
            );
            assert!(
                reactor
                    .sys
                    .latency_ring
                    .borrow()
                    .is_eventfd_submitted(&reactor.sys.eventfd_src),
                "later flush in the same pass must have submitted the pending eventfd read"
            );

            // Next pass sees eventfd submitted and arms throughput preemption.
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
            let armed = reactor.sys.throughput_preemption_timeout_src.take();
            assert!(
                armed.is_some(),
                "throughput preemption must arm once eventfd is submitted"
            );
            reactor.sys.throughput_preemption_timeout_src.set(armed);

            drop(timers);
            reactor
                .sys
                .wait(|| None, None, None, false, 0, || 0)
                .unwrap();
        });
    }
}
