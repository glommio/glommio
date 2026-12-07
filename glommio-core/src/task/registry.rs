//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Tracks tasks whose owner-thread resources still belong to an executor.

use core::{cell::Cell, marker::PhantomPinned, pin::Pin, ptr};

use super::{header::Header, utils::abort_on_panic};

/// An executor's intrusive list of tasks requiring owner-thread cleanup.
///
/// The hot list head stays ahead of the cold cleanup context `C`. Because
/// registered tasks store an intrusive pointer back to `head`, a registry must
/// be pinned (`Pin<&TaskRegistry<C>>`) before tasks can be spawned into it.
/// Dropping a non-empty registry automatically shuts down and unlinks any
/// remaining registered tasks before the registry's memory is reclaimed.
#[derive(Debug)]
#[repr(C)]
pub struct TaskRegistry<C = ()> {
    head: Cell<*mut Header>,
    context: C,
    shutting_down: Cell<bool>,
    /// Tracks whether the executor is currently inside an outer cleanup
    /// callback and its shutdown drain.
    pub cleanup_active: Cell<bool>,
    _pinned: PhantomPinned,
}

impl<C: Default> Default for TaskRegistry<C> {
    fn default() -> Self {
        Self::new(C::default())
    }
}

impl<C> TaskRegistry<C> {
    /// Creates an empty task registry carrying the caller-defined cleanup
    /// context `context`.
    pub fn new(context: C) -> Self {
        Self {
            head: Cell::new(ptr::null_mut()),
            context,
            shutting_down: Cell::new(false),
            cleanup_active: Cell::new(false),
            _pinned: PhantomPinned,
        }
    }

    /// Returns a reference to the caller-defined cleanup context stored in
    /// this registry.
    #[inline]
    pub fn context(&self) -> &C {
        &self.context
    }

    /// Returns `true` once shutdown has been requested on this registry.
    ///
    /// Cleanup contexts must also drain tasks spawned after shutdown is
    /// requested.
    #[inline]
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.get()
    }

    /// Marks the registry as shutting down so the outermost cleanup context
    /// drains all registered tasks.
    #[inline]
    pub fn request_shutdown(&self) {
        self.shutting_down.set(true);
    }

    /// Registers a task protected by its counted executor reference.
    ///
    /// # Safety
    /// - `task` must point to a valid, initialized [`Header`] belonging to a
    ///   newly allocated task that is not currently linked into any registry
    ///   (`(*task).prev_link.is_null()`).
    /// - All registry operations must happen on the owning core/thread.
    /// - Because `self` is pinned, `self.head`'s address remains stable until
    ///   `TaskRegistry::drop` unlinks all remaining entries; `task`'s own heap
    ///   allocation stays at a fixed address until unlinked.
    pub(crate) unsafe fn insert(self: Pin<&Self>, task: *mut Header) {
        debug_assert!((*task).prev_link.is_null());
        let head = self.head.get();
        (*task).prev_link = self.head.as_ptr();
        (*task).next = head;
        if !head.is_null() {
            (*head).prev_link = ptr::addr_of_mut!((*task).next);
        }
        self.head.set(task);
    }

    /// Unlinks a registered task without releasing its executor reference.
    ///
    /// # Safety
    /// - `task` must be currently linked into a live [`TaskRegistry`]
    ///   (`!(*task).prev_link.is_null()`).
    /// - Must only be called on the owning core/thread.
    pub(crate) unsafe fn remove(task: *mut Header) {
        let prev_link = (*task).prev_link;
        debug_assert!(!prev_link.is_null());
        let next = (*task).next;
        *prev_link = next;
        if !next.is_null() {
            (*next).prev_link = prev_link;
        }
        (*task).prev_link = ptr::null_mut();
        (*task).next = ptr::null_mut();
    }

    /// Cleans one registered task, including tasks added by earlier
    /// destructors.
    ///
    /// Shutdown unlinks the task before invoking destructors that may mutate
    /// the registry. Returns `true` if a task was cleaned, or `false` once the
    /// registry is empty.
    ///
    /// # Safety
    /// Internal invariant: every `Header` pointer linked in `self.head` owns a
    /// counted registry reference and valid `vtable.shutdown` function pointer.
    pub fn shutdown_next(&self) -> bool {
        debug_assert!(self.shutting_down.get() && self.cleanup_active.get());
        let task = self.head.get();
        if task.is_null() {
            return false;
        }
        unsafe { ((*task).vtable.shutdown)(task.cast()) };
        true
    }
}

impl<C> Drop for TaskRegistry<C> {
    fn drop(&mut self) {
        if self.head.get().is_null() {
            return;
        }
        self.shutting_down.set(true);
        let prev = self.cleanup_active.replace(true);
        abort_on_panic(|| while self.shutdown_next() {});
        self.cleanup_active.set(prev);
    }
}
