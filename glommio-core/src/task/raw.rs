//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Type-erased, single-allocation task state machine and reference counting.

use alloc::alloc::Layout;
use core::{
    future::Future,
    marker::PhantomData,
    mem::{self, ManuallyDrop},
    pin::Pin,
    ptr::NonNull,
    sync::atomic::{fence, AtomicBool, Ordering},
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};
use scopeguard::defer;

use crate::task::{
    header::{AtomicRefCount, Header, RefCount},
    internal::TaskHooks,
    registry::TaskRegistry,
    state::*,
    utils::{abort, abort_on_panic, extend},
    Task,
};

/// The static virtual table stored per monomorphized task type.
pub(crate) struct TaskVTable {
    /// Schedules an existing runnable, consuming its counted reference.
    pub(crate) schedule: unsafe fn(*const ()),

    /// Returns a pointer to the output stored after completion.
    pub(crate) get_output: unsafe fn(*const ()) -> *const (),

    /// Returns a pointer to the inline hook metadata stored after the header.
    pub(crate) get_meta: unsafe fn(*const ()) -> *const (),

    /// Cancels and releases a runnable task.
    pub(crate) drop_task: unsafe fn(*const ()),

    /// Cancels the task through its join handle.
    pub(crate) cancel: unsafe fn(*const ()),

    /// Cancels the task and drops its future unless it is being polled.
    pub(crate) cancel_in_place: unsafe fn(*const ()),

    /// Drops the join handle and any unread output.
    pub(crate) drop_handle: unsafe fn(*const ()),

    /// Destroys owner-thread resources during executor shutdown.
    pub(crate) shutdown: unsafe fn(*const ()),

    /// Runs the task.
    pub(crate) run: unsafe fn(*const ()) -> bool,

    /// Queries the currently active executor ID for `Debug` formatting.
    pub(crate) current_executor_id: fn() -> Option<usize>,
}

/// Memory layout of a single-allocation task.
///
/// Contains:
/// 1. The allocation/deallocation `Layout` for the whole task.
/// 2. Byte offsets for the inline metadata, schedule closure, future, and
///    output union fields.
#[derive(Clone, Copy)]
pub(crate) struct TaskLayout {
    /// Memory layout of the whole task allocation.
    pub(crate) layout: Layout,

    /// Offset at which `H::Meta` is stored.
    pub(crate) offset_m: usize,

    /// Offset at which the schedule closure is stored.
    pub(crate) offset_s: usize,

    /// Offset at which the future is stored.
    pub(crate) offset_f: usize,

    /// Offset at which the output is stored (shared union with `offset_f`).
    pub(crate) offset_r: usize,
}

/// Raw pointers to the fields inside a heap-allocated task.
pub(crate) struct RawTask<F, R, S, H: TaskHooks> {
    /// The task header.
    pub(crate) header: *const Header,

    /// Inline per-task hook metadata (zero-sized unless instrumentation is used).
    pub(crate) meta: *mut H::Meta,

    /// The schedule closure.
    pub(crate) schedule: *const S,

    /// The future.
    pub(crate) future: *mut F,

    /// The output of the future.
    pub(crate) output: *mut R,

    /// Marker capturing the zero-sized runtime hooks type `H`.
    _hooks: PhantomData<fn() -> H>,
}

impl<F, R, S, H: TaskHooks> Copy for RawTask<F, R, S, H> {}

impl<F, R, S, H: TaskHooks> Clone for RawTask<F, R, S, H> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<F, R, S, H> RawTask<F, R, S, H>
where
    F: Future<Output = R>,
    S: Fn(Task),
    H: TaskHooks,
{
    const RAW_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
        Self::clone_waker,
        Self::wake,
        Self::do_wake,
        Self::drop_waker,
    );

    /// Cleanup notifications must not be confused with genuine wakes: consuming
    /// the sole external waker of a detached task must still poll its future.
    const CLEANUP_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
        Self::clone_cleanup_waker,
        Self::wake_cleanup,
        Self::do_cleanup,
        Self::drop_waker,
    );

    const TASK_VTABLE: TaskVTable = TaskVTable {
        schedule: Self::schedule_owned,
        get_output: Self::get_output,
        get_meta: Self::get_meta,
        drop_task: Self::drop_task,
        cancel: Self::cancel,
        cancel_in_place: Self::cancel_in_place,
        drop_handle: Self::drop_handle,
        shutdown: Self::shutdown,
        run: Self::run,
        current_executor_id: H::current_executor_id,
    };

    /// Allocates a task with the given `future` and `schedule` function.
    ///
    /// The initial runnable, join handle, and executor registry each own one
    /// counted reference. The registry comes from the owning executor, which
    /// need not be currently executing.
    ///
    /// # Safety
    /// The caller must guarantee that owner cleanup drops `future`, any stored
    /// output `R`, and `schedule` before any non-`'static` references captured
    /// by `F`, `R`, or `S` become invalid.
    ///
    /// Internal invariant: allocation uses `Self::task_layout().layout` (which
    /// always has non-zero size because `Header` is non-zero-sized) and writes
    /// every field at its aligned offset before publishing the pointer to
    /// `registry` and returning ownership of the initial runnable and handle
    /// references.
    pub(crate) unsafe fn allocate<C>(
        future: F,
        schedule: S,
        executor_id: usize,
        task_queue_index: usize,
        registry: Pin<&TaskRegistry<C>>,
        latency_matters: bool,
    ) -> NonNull<()> {
        let task_layout = abort_on_panic(Self::task_layout);
        let meta = H::create_meta();

        unsafe {
            let raw_task = match NonNull::new(alloc::alloc::alloc(task_layout.layout) as *mut ()) {
                None => abort(),
                Some(p) => p,
            };

            let raw = Self::from_ptr(raw_task.as_ptr());

            (raw.header as *mut Header).write(Header {
                executor_id,
                task_queue_index,
                state: SCHEDULED | HANDLE,
                latency_matters,
                references: AtomicRefCount::new(3),
                active: AtomicBool::new(true),
                prev_link: core::ptr::null_mut(),
                next: core::ptr::null_mut(),
                scheduling: false,
                awaiter: Default::default(),
                vtable: &Self::TASK_VTABLE,
            });

            raw.meta.write(meta);
            (raw.schedule as *mut S).write(schedule);
            raw.future.write(future);

            registry.insert(raw.header as *mut Header);

            raw_task
        }
    }

    /// Reads the task's immutable `executor_id`.
    ///
    /// # Safety
    /// `self.header` must point to a live, initialized [`Header`].
    unsafe fn my_id(&self) -> usize {
        (*self.header).executor_id
    }

    /// Reconstructs typed field pointers from an erased task allocation pointer.
    ///
    /// # Safety
    /// Internal invariant: `ptr` must originate from `Self::allocate` with
    /// matching `(F, R, S, H)` so every offset lies within the same allocation.
    #[inline]
    pub(crate) fn from_ptr(ptr: *const ()) -> Self {
        let task_layout = Self::task_layout();
        let p = ptr as *const u8;

        unsafe {
            Self {
                header: p as *const Header,
                meta: p.add(task_layout.offset_m) as *mut H::Meta,
                schedule: p.add(task_layout.offset_s) as *const S,
                future: p.add(task_layout.offset_f) as *mut F,
                output: p.add(task_layout.offset_r) as *mut R,
                _hooks: PhantomData,
            }
        }
    }

    /// Returns the memory layout for a task.
    #[inline]
    fn task_layout() -> TaskLayout {
        let layout_header = Layout::new::<Header>();
        let layout_meta = Layout::new::<H::Meta>();
        let layout_s = Layout::new::<S>();
        let layout_f = Layout::new::<F>();
        let layout_r = Layout::new::<R>();

        let size_union = layout_f.size().max(layout_r.size());
        let align_union = layout_f.align().max(layout_r.align());
        let layout_union = Layout::from_size_align(size_union, align_union).unwrap();

        let layout = layout_header;
        let (layout, offset_m) = extend(layout, layout_meta);
        let (layout, offset_s) = extend(layout, layout_s);
        let (layout, offset_union) = extend(layout, layout_union);
        let offset_f = offset_union;
        let offset_r = offset_union;

        TaskLayout {
            layout,
            offset_m,
            offset_s,
            offset_f,
            offset_r,
        }
    }

    /// Wakes a task. Only the owning executor may access its local state.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// `ptr` must point to a live task allocated by `Self::allocate` whose
    /// caller holds a counted reference for the duration of this call.
    unsafe fn do_wake(ptr: *const ()) {
        let raw = Self::from_ptr(ptr);
        if !(*raw.header).active.load(Ordering::Acquire) {
            return;
        }
        if H::current_executor_id() != Some(raw.my_id()) {
            H::queue_foreign_wake(raw.my_id(), (*raw.header).latency_matters, || {
                Waker::from_raw(Self::clone_waker(ptr))
            });
            return;
        }

        let header = raw.header as *mut Header;
        let state = (*header).state;
        if state & (COMPLETED | CLOSED | SCHEDULED) == 0 {
            (*header).state |= SCHEDULED;
            if state & RUNNING == 0 {
                Self::schedule(ptr);
            }
        }
    }

    /// Wakes a task while consuming the caller's waker reference.
    ///
    /// Ownership is preserved even if a synchronous scheduling callback panics.
    ///
    /// # Safety
    /// `ptr` must be a live task pointer transferring one counted waker
    /// reference to this call.
    unsafe fn wake(ptr: *const ()) {
        let _waker = Waker::from_raw(RawWaker::new(ptr, &Self::RAW_WAKER_VTABLE));
        Self::do_wake(ptr);
    }

    /// Clones a task waker by incrementing the atomic reference count.
    ///
    /// # Safety
    /// `ptr` must point to a live task allocation with at least one existing
    /// reference.
    unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
        Self::increment_references(ptr as *const Header);
        RawWaker::new(ptr, &Self::RAW_WAKER_VTABLE)
    }

    /// Increments the task reference count, aborting on overflow or zero count.
    ///
    /// # Safety
    /// `header` must point to a live [`Header`] with at least one existing
    /// reference.
    #[inline]
    unsafe fn increment_references(header: *const Header) {
        let refs = (*header).references.fetch_add(1, Ordering::Relaxed);
        if refs <= 0 || refs == RefCount::MAX {
            abort();
        }
    }

    /// Releases a single reference after publishing any owner-thread cleanup.
    ///
    /// The last release may run anywhere: no future, output, or schedule
    /// closure remains.
    ///
    /// # Safety
    /// Caller must own one counted reference to `ptr` and must not dereference
    /// `ptr` after calling this function.
    #[inline]
    unsafe fn release(ptr: *const ()) {
        Self::release_references(ptr, 1);
    }

    /// Releases `count` references, destroying the task if the count hits zero.
    ///
    /// A concurrent final release may free the allocation immediately after
    /// our decrement: the header is never accessed on the nonfinal path.
    ///
    /// # Safety
    /// Caller must own `count` counted references to `ptr` and must not
    /// dereference `ptr` after calling this function.
    #[inline]
    unsafe fn release_references(ptr: *const (), count: RefCount) {
        let header = ptr as *const Header;
        let refs = (*header).references.fetch_sub(count, Ordering::Release);
        if refs < count {
            abort();
        }
        if refs == count {
            fence(Ordering::Acquire);
            Self::destroy(ptr);
        }
    }

    /// Releases a waker reference while arranging owner cleanup of an
    /// abandoned future.
    ///
    /// A CAS is necessary: concurrent drops must not both miss the transition
    /// to just the registry and the last waker, or touch memory after
    /// releasing it. Foreign cleanup transfers this reference to the
    /// notification so the owner can finish cleanup even before the submitting
    /// thread returns; `transferred` guarantees ownership is transferred at
    /// most once regardless of backend behavior. An acquire load of one
    /// reference proves exclusive ownership because no weak references can
    /// recreate ownership, allowing direct destruction.
    ///
    /// # Safety
    /// Caller must transfer ownership of one counted reference to `ptr`.
    unsafe fn drop_waker(ptr: *const ()) {
        let header = ptr as *const Header;
        let mut refs = (*header).references.load(Ordering::Acquire);
        loop {
            if refs <= 0 {
                abort();
            }
            if refs == 1 {
                Self::destroy(ptr);
                return;
            }
            if refs == 2 && (*header).active.load(Ordering::Acquire) {
                if H::current_executor_id() == Some((*header).executor_id) {
                    defer!(Self::release(ptr));
                    Self::do_cleanup(ptr);
                    return;
                }
                let mut transferred = false;
                H::queue_foreign_wake((*header).executor_id, (*header).latency_matters, || {
                    transferred = true;
                    Waker::from_raw(RawWaker::new(ptr, &Self::CLEANUP_WAKER_VTABLE))
                });
                if transferred {
                    return;
                }
            }
            match (*header).references.compare_exchange_weak(
                refs,
                refs - 1,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(current) => refs = current,
            }
        }
    }

    /// Clones a cleanup notification waker.
    ///
    /// # Safety
    /// `ptr` must point to a live task allocation with at least one existing
    /// reference.
    unsafe fn clone_cleanup_waker(ptr: *const ()) -> RawWaker {
        Self::increment_references(ptr as *const Header);
        RawWaker::new(ptr, &Self::CLEANUP_WAKER_VTABLE)
    }

    /// Delivers a cleanup notification while consuming the caller's reference.
    ///
    /// # Safety
    /// Caller must transfer ownership of one counted reference to `ptr`.
    unsafe fn wake_cleanup(ptr: *const ()) {
        let _waker = Waker::from_raw(RawWaker::new(ptr, &Self::CLEANUP_WAKER_VTABLE));
        Self::do_cleanup(ptr);
    }

    /// A last-drop notification schedules cancellation without polling again.
    ///
    /// Destruction runs through the scheduler so it has a task queue context
    /// and does not reenter reactor resources borrowed by the waker's caller.
    ///
    /// # Safety
    /// `ptr` must point to a live task whose caller holds a counted reference
    /// for the duration of this call.
    unsafe fn do_cleanup(ptr: *const ()) {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if !(*header).active.load(Ordering::Acquire) {
            return;
        }
        if H::current_executor_id() != Some(raw.my_id()) {
            H::queue_foreign_wake(raw.my_id(), (*header).latency_matters, || {
                Waker::from_raw(Self::clone_cleanup_waker(ptr))
            });
        } else if (*header).state & (HANDLE | SCHEDULED | RUNNING) == 0
            && (*header).references.load(Ordering::Acquire) == 2
        {
            Self::cancel(ptr);
        }
    }

    /// Creates a new runnable when a wake or cancellation needs to schedule it.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while holding at least
    /// one existing reference to `ptr`.
    unsafe fn schedule(ptr: *const ()) {
        Self::increment_references(ptr as *const Header);
        Self::schedule_owned(ptr);
    }

    /// Transfers a counted runnable into the schedule closure.
    ///
    /// The registry's reference protects the closure until the guard permits
    /// owner cleanup, including when the callback runs or drops the task
    /// synchronously.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread, transferring ownership
    /// of one counted runnable reference to `ptr`.
    unsafe fn schedule_owned(ptr: *const ()) {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if (*header).state & SCHEDULE_DROPPED != 0 {
            Self::release(ptr);
            return;
        }
        let was_scheduling = mem::replace(&mut (*header).scheduling, true);
        defer! {
            (*header).scheduling = was_scheduling;
            Self::finish(ptr);
        }
        (*raw.schedule)(Task {
            raw_task: NonNull::new_unchecked(ptr as *mut ()),
        });
    }

    /// Marks the future/output union empty before calling user code in the
    /// future's destructor.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while `RUNNING` prevents
    /// concurrent polling or dropping of `raw.future`.
    unsafe fn drop_future(ptr: *const ()) {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if (*header).state & FUTURE_DROPPED == 0 {
            (*header).state |= FUTURE_DROPPED;
            abort_on_panic(|| raw.future.drop_in_place());
        }
    }

    /// Moves the unread output out so its destructor can unwind after task
    /// cleanup.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while holding a reference
    /// to `ptr`.
    unsafe fn take_output(ptr: *const ()) -> Option<R> {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if (*header).state & OUTPUT_PRESENT != 0 {
            (*header).state = ((*header).state & !OUTPUT_PRESENT) | CLOSED;
            Some(raw.output.read())
        } else {
            None
        }
    }

    /// Returns a pointer to the output slot in the future/output union.
    ///
    /// # Safety
    /// `ptr` must originate from `Self::allocate` with matching `(F, R, S, H)`.
    unsafe fn get_output(ptr: *const ()) -> *const () {
        Self::from_ptr(ptr).output as *const ()
    }

    /// Returns a pointer to the inline `H::Meta` field stored in the task.
    ///
    /// # Safety
    /// `ptr` must originate from `Self::allocate` with matching `(F, R, S, H)`.
    unsafe fn get_meta(ptr: *const ()) -> *const () {
        Self::from_ptr(ptr).meta as *const ()
    }

    /// Releases owner-only resources and then the registry's reference.
    ///
    /// The registry protects all destructor callbacks; its release may free
    /// the task.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while the caller holds at
    /// least one reference to `ptr` (in addition to any registry reference).
    unsafe fn finish(ptr: *const ()) {
        if Self::cleanup_owner(ptr) {
            Self::release(ptr);
        }
    }

    /// Cleans and unlinks the task, returning whether the caller must release
    /// the registry reference.
    ///
    /// Keeping it counted lets `run` combine both releases. `SCHEDULE_DROPPED`
    /// prevents reentry while the schedule closure is destroyed.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while the task header is
    /// live.
    unsafe fn cleanup_owner(ptr: *const ()) -> bool {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if (*header).state & SCHEDULE_DROPPED != 0
            || (*header).state & FUTURE_DROPPED == 0
            || (*header).state & RUNNING != 0
            || (*header).scheduling
        {
            return false;
        }
        (*header).active.store(false, Ordering::Release);
        (*header).state |= SCHEDULE_DROPPED;
        abort_on_panic(|| (raw.schedule as *mut S).drop_in_place());
        Header::notify(&(*header).awaiter, None);

        if !(*header).prev_link.is_null() {
            TaskRegistry::<()>::remove(header);
        }
        abort_on_panic(|| H::on_detach(ptr));
        true
    }

    /// Cancels without polling.
    ///
    /// `RUNNING` also protects the future while its destructor is executing,
    /// so reentrant handle/waker operations defer work.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while the task header is
    /// live.
    unsafe fn close(ptr: *const ()) {
        let header = ptr as *mut Header;
        (*header).state |= CLOSED;
        (*header).active.store(false, Ordering::Release);
        if (*header).state & RUNNING == 0 {
            (*header).state = ((*header).state & !SCHEDULED) | RUNNING;
            Self::drop_future(ptr);
            (*header).state &= !RUNNING;
            Header::notify(&(*header).awaiter, None);
        }
    }

    /// Cancels the task, scheduling a cleanup pass if it is not currently
    /// scheduled or running.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while the caller holds a
    /// live reference to `ptr`.
    unsafe fn cancel(ptr: *const ()) {
        let header = ptr as *mut Header;
        let state = (*header).state;
        if state & (COMPLETED | CLOSED) != 0 {
            return;
        }
        (*header).state |= CLOSED;
        (*header).active.store(false, Ordering::Release);
        if state & (SCHEDULED | RUNNING) == 0 {
            (*header).state |= SCHEDULED;
            Self::schedule(ptr);
        }
        Header::notify(&(*header).awaiter, None);
    }

    /// Cancels the task and drops its future immediately unless it is being
    /// polled right now.
    ///
    /// A future being polled cannot be dropped here; the poll drops it on
    /// return because the task is closed. `RUNNING` defers reentrant work
    /// meanwhile.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread while the caller holds a
    /// live reference to `ptr`.
    unsafe fn cancel_in_place(ptr: *const ()) {
        Self::cancel(ptr);
        let header = ptr as *mut Header;
        if (*header).state & RUNNING == 0 {
            (*header).state |= RUNNING;
            Self::drop_future(ptr);
            (*header).state &= !RUNNING;
        }
    }

    /// Drops unread outputs locally and routes abandoned futures through owner
    /// cleanup.
    ///
    /// An acquire load of one reference proves exclusive ownership of a
    /// cleaned task.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread, transferring ownership
    /// of the `JoinHandle` reference to `ptr`.
    unsafe fn drop_handle(ptr: *const ()) {
        let header = ptr as *mut Header;
        (*header).state &= !HANDLE;
        let output = Self::take_output(ptr);
        if (*header).state & SCHEDULE_DROPPED != 0
            && (*header).references.load(Ordering::Acquire) == 1
        {
            Self::destroy(ptr);
        } else {
            defer!(Self::drop_waker(ptr));
            Self::finish(ptr);
            if (*header).state & (SCHEDULED | RUNNING | CLOSED | COMPLETED) == 0
                && (*header).references.load(Ordering::Acquire) == 2
            {
                Self::cancel(ptr);
            }
        }
        drop(output);
    }

    /// Cancels and releases a runnable `Task` reference.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread, transferring ownership
    /// of the runnable reference to `ptr`.
    unsafe fn drop_task(ptr: *const ()) {
        Self::close(ptr);
        Self::finish(ptr);
        Self::release(ptr);
    }

    /// Unlinks the task from the registry and destroys owner-thread resources.
    ///
    /// Unlinks before invoking destructors, which can reenter executor
    /// shutdown. A running poll or schedule callback retains the registry
    /// reference until its guard can finish cleanup, even if the registry
    /// itself is destroyed. The registry may own the only reference at
    /// shutdown entry.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread for a task currently
    /// linked in the registry.
    unsafe fn shutdown(ptr: *const ()) {
        Self::increment_references(ptr as *const Header);
        TaskRegistry::<()>::remove(ptr as *mut Header);
        Self::close(ptr);
        Self::finish(ptr);
        Self::release(ptr);
    }

    /// Drops the inline metadata and inert header, then deallocates the task.
    ///
    /// Only the inert header and `Send + Sync` metadata remain when the count
    /// reaches zero. In particular, the `!Send` output was taken or destroyed
    /// before releasing the handle. The acquire load or fence in the final
    /// release observes owner cleanup.
    ///
    /// # Safety
    /// Caller must hold exclusive final ownership of `ptr` (reference count
    /// reached zero after acquiring owner cleanup).
    unsafe fn destroy(ptr: *const ()) {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        debug_assert_eq!(
            (*header).state & (FUTURE_DROPPED | SCHEDULE_DROPPED | OUTPUT_PRESENT | HANDLE),
            FUTURE_DROPPED | SCHEDULE_DROPPED,
        );
        debug_assert!((*header).prev_link.is_null());
        debug_assert!((*header).awaiter.get_mut().is_none());
        let dealloc_guard = abort_on_panic(|| H::before_dealloc(ptr));
        abort_on_panic(|| raw.meta.drop_in_place());
        abort_on_panic(|| header.drop_in_place());
        let layout = Self::task_layout().layout;
        alloc::alloc::dealloc(ptr as *mut u8, layout);
        abort_on_panic(|| drop(dealloc_guard));
    }

    /// Polls once while holding the runnable reference, transferring it when a
    /// wake received during polling schedules the task again. After the
    /// transfer the schedule callback owns the runnable, whether it runs,
    /// drops, or panics synchronously.
    ///
    /// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
    ///
    /// # Safety
    /// Must only be called on the owning core/thread, transferring ownership
    /// of the runnable reference to `ptr`.
    unsafe fn run(ptr: *const ()) -> bool {
        let raw = Self::from_ptr(ptr);
        let header = raw.header as *mut Header;
        if (*header).state & (CLOSED | COMPLETED) != 0 {
            Self::drop_task(ptr);
            return false;
        }
        (*header).state = ((*header).state & !SCHEDULED) | RUNNING;
        let waker = ManuallyDrop::new(Waker::from_raw(RawWaker::new(ptr, &Self::RAW_WAKER_VTABLE)));
        let guard = PollGuard(raw);
        let poll = Pin::new_unchecked(&mut *raw.future).poll(&mut Context::from_waker(&waker));

        match poll {
            Poll::Ready(output) => {
                (*header).active.store(false, Ordering::Release);
                Self::drop_future(ptr);
                raw.output.write(output);
                (*header).state = ((*header).state & !SCHEDULED) | COMPLETED | OUTPUT_PRESENT;
                if (*header).state & HANDLE == 0 || (*header).state & CLOSED != 0 {
                    drop(Self::take_output(ptr));
                }
                (*header).state &= !RUNNING;
                Header::notify(&(*header).awaiter, None);
            }
            Poll::Pending => {
                if (*header).state & CLOSED != 0 {
                    Self::drop_future(ptr);
                    (*header).state &= !(RUNNING | SCHEDULED);
                    Header::notify(&(*header).awaiter, None);
                } else {
                    (*header).state &= !RUNNING;
                    if (*header).state & SCHEDULED != 0 {
                        mem::forget(guard);
                        Self::schedule_owned(ptr);
                        return true;
                    } else if (*header).state & HANDLE == 0
                        && (*header).references.load(Ordering::Acquire) == 2
                    {
                        Self::close(ptr);
                    }
                }
            }
        }
        let release_registry = Self::cleanup_owner(ptr);
        mem::forget(guard);
        if release_registry {
            Self::release_references(ptr, 2);
        } else {
            Self::drop_waker(ptr);
        }
        false
    }
}

/// Cancels a task and releases its runnable reference if polling unwinds.
struct PollGuard<F, R, S, H>(RawTask<F, R, S, H>)
where
    F: Future<Output = R>,
    S: Fn(Task),
    H: TaskHooks;

/// Modelled by the test-only `executor::window_model`: mirror changes there and rerun it.
impl<F, R, S, H> Drop for PollGuard<F, R, S, H>
where
    F: Future<Output = R>,
    S: Fn(Task),
    H: TaskHooks,
{
    /// # Safety
    /// Internal invariant: `self.0` holds the live runnable reference while
    /// polling is active, and `PollGuard` is only dropped if polling unwinds.
    fn drop(&mut self) {
        unsafe {
            let header = self.0.header as *mut Header;
            (*header).state |= CLOSED | RUNNING;
            (*header).active.store(false, Ordering::Release);
            RawTask::<F, R, S, H>::drop_future(header as *const ());
            (*header).state &= !(RUNNING | SCHEDULED);
            Header::notify(&(*header).awaiter, None);
            RawTask::<F, R, S, H>::finish(header as *const ());
            RawTask::<F, R, S, H>::release(header as *const ());
        }
    }
}
