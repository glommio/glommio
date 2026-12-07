//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Handle awaiting the result of a spawned task.

use core::{
    fmt,
    future::Future,
    marker::{PhantomData, Unpin},
    pin::Pin,
    ptr::NonNull,
    task::{Context, Poll},
};

use crate::task::{header::Header, state::*};

/// A handle that awaits the result of a task.
///
/// This type is a future that resolves to an `Option<R>` where:
///
/// * `None` indicates the task has panicked or was canceled.
/// * `Some(result)` indicates the task has completed with `result` of type `R`.
pub struct JoinHandle<R> {
    /// A raw task pointer.
    pub(crate) raw_task: NonNull<()>,

    /// A marker capturing generic type `R`.
    pub(crate) _marker: PhantomData<R>,
}

impl<R> Unpin for JoinHandle<R> {}

impl<R> JoinHandle<R> {
    /// Returns the raw task pointer identifying this task allocation.
    #[inline]
    pub fn raw_ptr(&self) -> *const () {
        self.raw_task.as_ptr()
    }

    /// Returns the task allocation's address without exposing pointer
    /// provenance.
    #[inline]
    pub fn address(&self) -> usize {
        self.raw_task.as_ptr().addr()
    }

    /// Whether the task has finished or been canceled, so that its future
    /// is never polled again.
    ///
    /// # Safety
    /// Internal invariant: the handle holds a counted reference, so the header
    /// is live. `state` is written only on the owning core/thread, and
    /// `JoinHandle` is `!Send` and `!Sync`, so this read happens on the owning
    /// core/thread without creating a reference to the header.
    pub fn is_finished(&self) -> bool {
        let header = self.raw_task.as_ptr() as *const Header;
        unsafe { (*header).state & (COMPLETED | CLOSED) != 0 }
    }

    /// Cancels the task.
    ///
    /// If the task has already completed, calling this method has no effect.
    /// When a task is canceled, its future will not be polled again.
    ///
    /// # Safety
    /// Internal invariant: the handle owns a live reference to `raw_task` and
    /// is called on the owning core/thread.
    pub fn cancel(&self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        unsafe {
            ((*header).vtable.cancel)(ptr);
        }
    }

    /// Cancels the task and drops its future before returning, unless the
    /// future is being polled right now.
    ///
    /// # Safety
    /// Internal invariant: the handle owns a live reference to `raw_task` and
    /// is called on the owning core/thread.
    pub fn cancel_in_place(&self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        unsafe {
            ((*header).vtable.cancel_in_place)(ptr);
        }
    }
}

impl<R> Drop for JoinHandle<R> {
    /// # Safety
    /// Internal invariant: transfers ownership of the handle's counted
    /// reference to `vtable.drop_handle` on the owning core/thread.
    fn drop(&mut self) {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        unsafe {
            ((*header).vtable.drop_handle)(ptr);
        }
    }
}

impl<R> Future for JoinHandle<R> {
    type Output = Option<R>;

    /// Polls the task's completion state.
    ///
    /// If the task has been closed, the awaiter is notified and `None` is
    /// returned: a queued runnable can outlive executor shutdown, so if the
    /// task is scheduled or running we wait only for the future itself to be
    /// dropped, and the current task's waker is registered until then.
    ///
    /// # Safety
    /// Internal invariant: `self` owns a live handle reference on the owning
    /// core/thread, no exclusive reference to `Header` is created across user
    /// waker callbacks, and `output.read()` is called at most once before
    /// clearing `OUTPUT_PRESENT` and setting `CLOSED`.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *mut Header;

        unsafe {
            let state = (*header).state;

            if state & CLOSED != 0 {
                if state & FUTURE_DROPPED == 0 || state & RUNNING != 0 {
                    Header::register(&(*header).awaiter, cx.waker());
                    return Poll::Pending;
                }

                Header::notify(&(*header).awaiter, Some(cx.waker()));
                return Poll::Ready(None);
            }

            if state & COMPLETED == 0 {
                Header::register(&(*header).awaiter, cx.waker());
                return Poll::Pending;
            }

            (*header).state = (state | CLOSED) & !OUTPUT_PRESENT;

            Header::notify(&(*header).awaiter, Some(cx.waker()));

            let output = ((*header).vtable.get_output)(ptr) as *mut R;
            Poll::Ready(Some(output.read()))
        }
    }
}

impl<R> fmt::Debug for JoinHandle<R> {
    /// # Safety
    /// Internal invariant: `self` owns a live reference to `raw_task` on the
    /// owning core/thread.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ptr = self.raw_task.as_ptr();
        let header = ptr as *const Header;
        let snapshot = unsafe { Header::snapshot(header) };

        f.debug_struct("JoinHandle")
            .field("header", &snapshot)
            .finish()
    }
}
