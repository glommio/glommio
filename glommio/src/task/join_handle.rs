//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

use core::{
    fmt,
    future::Future,
    marker::Unpin,
    mem::ManuallyDrop,
    pin::Pin,
    task::{Context, Poll},
};

use crate::dbg_context;

/// A handle that awaits the result of a task.
///
/// This type is a future that resolves to an `Option<R>` where:
///
/// * `None` indicates the task has panicked or was canceled.
/// * `Some(result)` indicates the task has completed with `result` of type `R`.
pub struct JoinHandle<R> {
    inner: ManuallyDrop<glommio_core::task::JoinHandle<R>>,
}

impl<R> Unpin for JoinHandle<R> {}

impl<R> JoinHandle<R> {
    #[inline]
    pub(crate) fn from_core(inner: glommio_core::task::JoinHandle<R>) -> Self {
        Self {
            inner: ManuallyDrop::new(inner),
        }
    }

    /// Returns the task allocation's address without exposing pointer
    /// provenance.
    #[cfg(test)]
    #[inline]
    pub(crate) fn address(&self) -> usize {
        self.inner.address()
    }

    /// Returns whether the task has finished running (either completed or
    /// cancelled/closed).
    #[cfg(test)]
    #[inline]
    pub(crate) fn is_finished(&self) -> bool {
        self.inner.is_finished()
    }

    /// Cancels the task.
    ///
    /// If the task has already completed, calling this method will have no
    /// effect.
    ///
    /// When a task is canceled, its future will not be polled again.
    pub fn cancel(&self) {
        dbg_context!(self.inner.raw_ptr(), "cancel", {
            self.inner.cancel();
        });
    }

    /// Cancels the task and drops its future before returning, unless the
    /// future is being polled right now.
    pub(crate) fn cancel_in_place(&self) {
        dbg_context!(self.inner.raw_ptr(), "cancel_in_place", {
            self.inner.cancel_in_place();
        });
    }
}

impl<R> Drop for JoinHandle<R> {
    /// # Safety
    /// Internal invariant: `self.inner` is dropped once here inside the
    /// debugging context and never accessed again.
    fn drop(&mut self) {
        dbg_context!(self.inner.raw_ptr(), "drop_join_handle", {
            unsafe { ManuallyDrop::drop(&mut self.inner) };
        });
    }
}

impl<R> Future for JoinHandle<R> {
    type Output = Option<R>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut *self.get_mut().inner).poll(cx)
    }
}

impl<R> fmt::Debug for JoinHandle<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}
