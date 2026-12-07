//! A cell initialised at most once, possibly by an async initialiser.
//!
//! [`core::cell::OnceCell`] cannot help when the value must be produced by
//! something that awaits -- opening a file, resolving a name, asking a peer.
//! This one can, and it guarantees the initialiser runs once even when several
//! tasks reach the cell while initialisation is still in flight: the later
//! arrivals wait for the first rather than starting their own.
//!
//! # Examples
//!
//! ```
//! use core::{
//!     future::Future,
//!     pin::pin,
//!     task::{Context, Poll, Waker},
//! };
//! use glommio_core::sync::OnceCell;
//!
//! let cell = OnceCell::new();
//! let mut fut = pin!(cell.get_or_init(|| async { 42 }));
//! let mut cx = Context::from_waker(Waker::noop());
//! assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(&42));
//! ```

use super::Semaphore;
use core::{
    cell::Cell,
    convert::Infallible,
    fmt,
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll},
};
use pin_project::pin_project;

/// A cell holding a value that is initialised at most once.
pub struct OnceCell<T> {
    value: core::cell::OnceCell<T>,
    /// Held for the duration of an initialisation, so a second caller waits
    /// for the first instead of running its own initialiser.
    initialising: Semaphore,
    /// True only while the initialiser is *being polled*, which on a
    /// single-threaded executor is exactly the window in which no other task
    /// can be running. A call arriving while this is set therefore comes from
    /// the initialiser's own call stack, and waiting for the permit would be
    /// waiting for itself.
    ///
    /// It is deliberately not set while the initialiser is merely *suspended*:
    /// another task reaching the cell then is the case this type exists to
    /// serve, and it must queue rather than panic.
    in_initialiser: Cell<bool>,
}

/// Polls an initialiser while marking its cell as "on the call stack".
///
/// The flag is raised for the duration of each `poll` and lowered on the way
/// out, including when the initialiser panics, so an abandoned initialisation
/// cannot leave the cell permanently un-enterable.
#[pin_project]
struct Guarded<'a, Fut> {
    #[pin]
    inner: Fut,
    flag: &'a Cell<bool>,
}

impl<Fut: Future> Future for Guarded<'_, Fut> {
    type Output = Fut::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fut::Output> {
        let this = self.project();
        let flag = *this.flag;

        flag.set(true);
        let _lower = scopeguard::guard((), |()| flag.set(false));
        this.inner.poll(cx)
    }
}

/// Polls `inner` while refusing to proceed from inside this cell's own
/// initialiser.
///
/// Checked on every poll rather than once on entry. A future can be created
/// outside the initialiser, where the check passes because the flag is still
/// clear, and then handed in and awaited inside it.
#[pin_project]
struct RefusingReentry<'a, Fut> {
    #[pin]
    inner: Fut,
    flag: &'a Cell<bool>,
}

impl<Fut: Future> Future for RefusingReentry<'_, Fut> {
    type Output = Fut::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fut::Output> {
        let this = self.project();
        assert!(
            !this.flag.get(),
            "OnceCell initialiser re-entered its own cell; it would wait for itself forever"
        );
        this.inner.poll(cx)
    }
}

impl<T> OnceCell<T> {
    /// Creates an empty cell.
    pub fn new() -> Self {
        OnceCell {
            value: core::cell::OnceCell::new(),
            initialising: Semaphore::new(1),
            in_initialiser: Cell::new(false),
        }
    }

    /// Returns the value, or `None` if the cell is still empty.
    pub fn get(&self) -> Option<&T> {
        self.value.get()
    }

    /// Returns whether the cell holds a value.
    pub fn is_initialized(&self) -> bool {
        self.get().is_some()
    }

    /// Sets the value if the cell is empty and nothing is initialising it.
    ///
    /// # Errors
    ///
    /// Hands `value` back in two cases: the cell already holds one, or a
    /// [`get_or_init`](Self::get_or_init) is in flight and suspended in its
    /// initialiser. [`is_initialized`](Self::is_initialized) tells them apart.
    pub fn set(&self, value: T) -> Result<(), T> {
        let Ok(_permit) = self.initialising.try_acquire_permit(1) else {
            return Err(value);
        };

        self.value.set(value)?;
        self.initialising.close();
        Ok(())
    }

    /// Returns a mutable reference to the value, or `None` if the cell is
    /// still empty.
    pub fn get_mut(&mut self) -> Option<&mut T> {
        self.value.get_mut()
    }

    /// Takes the value out, leaving the cell empty and reusable.
    ///
    /// Returns `None` if the cell was empty.
    pub fn take(&mut self) -> Option<T> {
        mem::take(self).value.into_inner()
    }

    /// Consumes the cell and returns the value it holds, if any.
    pub fn into_inner(self) -> Option<T> {
        self.value.into_inner()
    }

    /// Returns the value, running a fallible `init` to produce it if the cell
    /// is empty.
    ///
    /// **A failed initialiser does not poison the cell.** Lazily-initialised
    /// resources are usually fallible -- connecting to a catalog, opening a
    /// file -- and a transient failure should leave the next caller free to
    /// try again. A caller queued behind one that failed runs its own
    /// initialiser rather than inheriting the error.
    pub async fn get_or_try_init<F, Fut, E>(&self, init: F) -> Result<&T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        if let Some(value) = self.get() {
            return Ok(value);
        }

        let Ok(_permit) = (RefusingReentry {
            inner: self.initialising.acquire_permit(1),
            flag: &self.in_initialiser,
        })
        .await
        else {
            return Ok(self
                .get()
                .expect("the semaphore is closed only after a value lands"));
        };

        if self.get().is_none() {
            let building = {
                self.in_initialiser.set(true);
                let _armed = scopeguard::guard((), |()| self.in_initialiser.set(false));
                init()
            };
            let value = Guarded {
                inner: building,
                flag: &self.in_initialiser,
            }
            .await?;
            if self.value.set(value).is_err() {
                unreachable!("the permit excludes every other writer");
            }
            self.initialising.close();
        }

        Ok(self.get().expect("the cell was just initialised"))
    }

    /// Returns the value, running `init` to produce it if the cell is empty.
    ///
    /// If another task is already initialising the cell, this waits for that
    /// one to finish rather than running `init`, so however many callers
    /// arrive only one initialiser runs at a time. That is not the same as
    /// running once: an initialiser that panics or is dropped part-way leaves
    /// the cell empty, and the next caller runs its own.
    ///
    /// # Panics
    ///
    /// If called from inside this cell's own initialiser. See
    /// [`get_or_try_init`](Self::get_or_try_init).
    pub async fn get_or_init<F, Fut>(&self, init: F) -> &T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        self.get_or_try_init(|| async { Ok::<T, Infallible>(init().await) })
            .await
            .unwrap()
    }
}

impl<T: fmt::Debug> fmt::Debug for OnceCell<T> {
    /// Prints the value the cell holds, not the machinery that guards its
    /// initialisation.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut tuple = f.debug_tuple("OnceCell");
        match self.get() {
            Some(value) => tuple.field(value),
            None => tuple.field(&format_args!("<uninit>")),
        };
        tuple.finish()
    }
}

impl<T: Clone> Clone for OnceCell<T> {
    /// Clones the value, if there is one, into a fresh cell.
    ///
    /// The semaphore is not shared: the clone gets its own, so an
    /// initialisation in flight on the original does not block the copy.
    ///
    /// `&self` is enough to clone, so this can run while an initialiser is
    /// suspended. An unpublished value is not in the cell yet, so the clone
    /// comes out empty and is free to initialise itself. Only a published
    /// value is copied.
    fn clone(&self) -> Self {
        match self.get() {
            Some(value) => OnceCell::from(value.clone()),
            None => OnceCell::new(),
        }
    }
}

impl<T: PartialEq> PartialEq for OnceCell<T> {
    /// Compares the values, so two empty cells are equal and an empty cell
    /// never equals a full one.
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl<T: Eq> Eq for OnceCell<T> {}

impl<T> From<T> for OnceCell<T> {
    /// Builds a cell already holding `value`.
    fn from(value: T) -> Self {
        let cell = OnceCell {
            value: core::cell::OnceCell::from(value),
            initialising: Semaphore::new(1),
            in_initialiser: Cell::new(false),
        };
        cell.initialising.close();
        cell
    }
}

impl<T> Default for OnceCell<T> {
    fn default() -> Self {
        OnceCell::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use core::task::{Context, Poll, Waker};

    /// A panicking initialiser must lower the flag on its way out, or the cell
    /// would refuse every later caller.
    #[test]
    fn a_panicking_initialiser_leaves_the_cell_usable() {
        let cell: OnceCell<u32> = OnceCell::new();

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut fut = Box::pin(cell.get_or_init(|| async { panic!("initialiser gave up") }));
            let mut cx = Context::from_waker(Waker::noop());
            let _ = fut.as_mut().poll(&mut cx);
        }));
        assert!(panicked.is_err(), "the initialiser's panic propagated");

        assert!(
            !cell.in_initialiser.get(),
            "the flag was lowered despite the panic"
        );
        let mut fut = Box::pin(cell.get_or_init(|| async { 5 }));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(&5));
    }
}
