//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience

//! Read-write locks.
//!
//! Provides functionality similar to the ['std::sync::RwLock'] except that lock
//! can not be poisoned.
//!
//! # Examples
//!
//! ```
//! use glommio::{sync::RwLock, LocalExecutor};
//! let lock = RwLock::new(5);
//! let ex = LocalExecutor::default();
//!
//! ex.run(async move {
//!     // many reader locks can be held at once
//!     {
//!         let r1 = lock.read().await.unwrap();
//!         let r2 = lock.read().await.unwrap();
//!         assert_eq!(*r1, 5);
//!         assert_eq!(*r2, 5);
//!     } // read locks are dropped at this point
//!
//!     // only one write lock may be held, however
//!     {
//!         let mut w = lock.write().await.unwrap();
//!         *w += 1;
//!         assert_eq!(*w, 6);
//!     } // write lock is dropped here
//! });
//! ```
use std::ops::{Deref, DerefMut};

use crate::GlommioError;

/// A type alias for the result of a lock method which can be suspended.
pub type LockResult<T> = Result<T, GlommioError<()>>;

/// A type alias for the result of a non-suspending locking method.
pub type TryLockResult<T> = Result<T, GlommioError<()>>;

/// A reader-writer lock
///
/// This type of lock allows a number of readers or at most one writer at any
/// point in time. The write portion of this lock typically allows modification
/// of the underlying data (exclusive access) and the read portion of this lock
/// typically allows for read-only access (shared access).
///
/// An `RwLock` will allow any number of readers to acquire the lock as long as
/// a writer is neither holding the lock nor already waiting for it.
///
/// The priority policy of the lock is based on FIFO policy. Fibers will be
/// granted access in the order in which access to the lock was requested. Once
/// a waiting future is woken, it reserves its turn until it is polled or
/// dropped so newly arriving callers cannot barge past it.
///
/// The lock is not reentrant. Requesting write access while already holding any
/// guard on the same fiber always deadlocks, and requesting a second read guard
/// on the same fiber while holding a read guard can deadlock if a writer queues
/// between the two calls.
///
/// The type parameter `T` represents the data that this lock protects. The RAII
/// guards returned from the locking methods implement [`Deref`] (and
/// [`DerefMut`] for the `write` methods) to allow access to the content of the
/// lock.
///
///
/// # Examples
///
/// ```
/// use glommio::{sync::RwLock, LocalExecutor};
///
/// let lock = RwLock::new(5);
/// let ex = LocalExecutor::default();
///
/// ex.run(async move {
///     // many reader locks can be held at once
///     {
///         let r1 = lock.read().await.unwrap();
///         let r2 = lock.read().await.unwrap();
///         assert_eq!(*r1, 5);
///         assert_eq!(*r2, 5);
///     } // read locks are dropped at this point
///
///     // only one write lock may be held, however
///     {
///         let mut w = lock.write().await.unwrap();
///         *w += 1;
///         assert_eq!(*w, 6);
///     } // write lock is dropped here
/// });
/// ```
#[derive(Debug)]
pub struct RwLock<T> {
    inner: glommio_core::sync::RwLock<T>,
}

/// RAII structure used to release the shared read access of a lock when
/// dropped.
///
/// This structure is created by the [`read`] and [`try_read`] methods on
/// [`RwLock`].
///
/// [`read`]: RwLock::read
/// [`try_read`]: RwLock::try_read
#[derive(Debug)]
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockReadGuard<'a, T> {
    inner: glommio_core::sync::RwLockReadGuard<'a, T>,
}

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// RAII structure used to release the exclusive write access of a lock when
/// dropped.
///
/// This structure is created by the [`write`] and [`try_write`] methods
/// on [`RwLock`].
///
/// [`write`]: RwLock::write
/// [`try_write`]: RwLock::try_write
#[must_use = "if unused the RwLock will immediately unlock"]
#[derive(Debug)]
pub struct RwLockWriteGuard<'a, T> {
    inner: glommio_core::sync::RwLockWriteGuard<'a, T>,
}

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl<T> RwLock<T> {
    /// Creates a new instance of an `RwLock<T>` which is unlocked.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::RwLock;
    ///
    /// let lock = RwLock::new(5);
    /// ```
    pub fn new(value: T) -> Self {
        RwLock {
            inner: glommio_core::sync::RwLock::new(value),
        }
    }

    /// Returns a mutable reference to the underlying data.
    ///
    /// Since this call borrows the `RwLock` mutably, no actual locking needs to
    /// take place -- the mutable borrow statically guarantees no locks exist.
    ///
    /// # Errors
    ///
    /// This function will return an error if the RwLock is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::RwLock, LocalExecutor};
    ///
    /// let mut lock = RwLock::new(0);
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     *lock.get_mut().unwrap() = 10;
    ///     assert_eq!(*lock.read().await.unwrap(), 10);
    /// });
    /// ```
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut().map_err(GlommioError::from_lock)
    }

    /// Locks this RwLock with shared read access, suspending the current fiber
    /// until lock can be acquired.
    ///
    /// The calling fiber will be suspended until no writer holds the lock or is
    /// already waiting ahead of it. There may be other readers currently inside
    /// the lock when this method returns.
    ///
    /// Because new readers wait behind queued writers, calling `read` a second
    /// time on the same fiber while still holding a read guard can deadlock if
    /// a writer queues in between.
    ///
    /// Returns an RAII guard which will release this fiber's shared access
    /// once guard is dropped.
    ///
    /// # Errors
    ///
    /// This function will return an error if the RwLock is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use futures::future::join;
    /// use glommio::{sync::RwLock, LocalExecutor};
    /// use std::rc::Rc;
    ///
    /// let lock = Rc::new(RwLock::new(1));
    /// let c_lock = lock.clone();
    ///
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     let first_reader = glommio::spawn_local(async move {
    ///         let n = lock.read().await.unwrap();
    ///         assert_eq!(*n, 1);
    ///     })
    ///     .detach();
    ///
    ///     let second_reader = glommio::spawn_local(async move {
    ///         let r = c_lock.read().await;
    ///         assert!(r.is_ok());
    ///     })
    ///     .detach();
    ///
    ///     join(first_reader, second_reader).await;
    /// });
    /// ```
    pub async fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        self.inner
            .read()
            .await
            .map(|inner| RwLockReadGuard { inner })
            .map_err(GlommioError::from_lock)
    }

    /// Locks this RwLock with exclusive write access, suspending the current
    /// task until RwLock can be acquired.
    ///
    /// This function will not return while other writers or other readers
    /// currently have access to the lock.
    ///
    /// Returns an RAII guard which will drop the write access of this RwLock
    /// when dropped.
    ///
    /// # Errors
    ///
    /// This function will return an error if the RwLock is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::RwLock, LocalExecutor};
    ///
    /// let lock = RwLock::new(1);
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     let mut n = lock.write().await.unwrap();
    ///     *n = 2;
    ///
    ///     assert!(lock.try_read().is_err());
    /// });
    /// ```
    pub async fn write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        self.inner
            .write()
            .await
            .map(|inner| RwLockWriteGuard { inner })
            .map_err(GlommioError::from_lock)
    }

    /// Attempts to acquire this RwLock with shared read access.
    ///
    /// If the access could not be granted at this time (because a writer holds
    /// the lock or is waiting ahead of this caller), then `Err` is returned.
    /// Otherwise, an RAII guard is returned which will release the shared
    /// access when guard is dropped.
    ///
    /// This function does not suspend.
    ///
    /// # Errors
    ///
    /// This function will return an error if the RwLock is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::RwLock;
    ///
    /// let lock = RwLock::new(1);
    ///
    /// match lock.try_read() {
    ///     Ok(n) => assert_eq!(*n, 1),
    ///     Err(_) => unreachable!(),
    /// };
    /// ```
    pub fn try_read(&self) -> TryLockResult<RwLockReadGuard<'_, T>> {
        self.inner
            .try_read()
            .map(|inner| RwLockReadGuard { inner })
            .map_err(GlommioError::from_lock)
    }

    /// Attempts to lock this RwLock with exclusive write access.
    ///
    /// If the lock could not be acquired at this time (because any reader or
    /// writer holds the lock or any waiter is waiting ahead of this caller),
    /// then `Err` is returned. Otherwise, an RAII guard is returned which will
    /// release the lock when guard is dropped.
    ///
    /// This function does not suspend.
    ///
    /// # Errors
    ///
    /// This function will return an error if the RwLock is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::RwLock, LocalExecutor};
    ///
    /// let lock = RwLock::new(1);
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     let n = lock.read().await.unwrap();
    ///     assert_eq!(*n, 1);
    ///
    ///     assert!(lock.try_write().is_err());
    /// });
    /// ```
    pub fn try_write(&self) -> TryLockResult<RwLockWriteGuard<'_, T>> {
        self.inner
            .try_write()
            .map(|inner| RwLockWriteGuard { inner })
            .map_err(GlommioError::from_lock)
    }

    /// Indicates whether current RwLock is closed. Once lock is closed all
    /// subsequent calls to the methods which requests lock access will
    /// return `Err`.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::RwLock;
    ///
    /// let lock = RwLock::new(());
    ///
    /// lock.close();
    ///
    /// assert!(lock.is_closed());
    /// ```
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Closes current RwLock. Once lock is closed all being hold accesses will
    /// be released and all subsequent calls to the methods to request lock
    /// access will return `Err`.
    ///
    /// # Errors
    ///
    /// This function will return an error if RwLock is still hold by any
    /// reader(s) or writer
    ///
    /// # Examples
    ///
    ///```
    /// use glommio::{
    ///     sync::{RwLock, Semaphore},
    ///     LocalExecutor,
    /// };
    /// use std::{cell::RefCell, rc::Rc};
    ///
    /// let lock = Rc::new(RwLock::new(()));
    /// let c_lock = lock.clone();
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     let lock = RwLock::new(());
    ///     let guard = lock.read().await.unwrap();
    ///     assert!(lock.close().is_err());
    ///
    ///     drop(guard);
    ///     lock.close().unwrap();
    ///
    ///     assert!(lock.read().await.is_err());
    /// });
    /// ```
    pub fn close(&self) -> LockResult<()> {
        self.inner.close().map_err(GlommioError::from_lock)
    }

    /// Consumes this [`RwLock`], returning the underlying data.
    ///
    ///
    /// # Errors
    ///
    /// This function will return an error if the [`RwLock`] is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::RwLock, LocalExecutor};
    ///
    /// let lock = RwLock::new(String::new());
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     {
    ///         let mut s = lock.write().await.unwrap();
    ///         *s = "modified".to_owned();
    ///     }
    ///
    ///     assert_eq!(lock.into_inner().unwrap(), "modified");
    /// });
    /// ```
    pub fn into_inner(self) -> LockResult<T> {
        self.inner.into_inner().map_err(GlommioError::from_lock)
    }
}

impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        enclose, sync::rwlock::RwLock, sync::Semaphore, timer::Timer, LocalExecutor, ResourceType,
    };
    use std::{
        cell::{Cell, RefCell},
        future::Future,
        pin::Pin,
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Poll, Wake, Waker},
        time::Duration,
    };

    #[derive(Eq, PartialEq, Debug)]
    struct NonCopy(i32);

    #[test]
    fn test_smoke() {
        test_executor!(async move {
            let lock = RwLock::new(());
            drop(lock.read().await.unwrap());
            drop(lock.write().await.unwrap());
            #[allow(clippy::mixed_read_write_in_expression)]
            drop((lock.read().await.unwrap(), lock.read().await.unwrap()));
            drop(lock.read().await.unwrap());
        });
    }

    #[test]
    fn test_frob() {
        test_executor!(async move {
            const N: u32 = 10;
            const M: usize = 1000;

            let r = Rc::new(RwLock::new(()));
            let mut futures = Vec::new();

            for _ in 0..N {
                let r = r.clone();

                let f = crate::spawn_local(async move {
                    for _ in 0..M {
                        if fastrand::u32(0..N) == 0 {
                            drop(r.write().await.unwrap());
                        } else {
                            drop(r.read().await.unwrap());
                        }
                    }
                });

                futures.push(f);
            }

            join_all(futures).await;
        });
    }

    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn flagged() -> (Arc<WakeFlag>, Waker) {
        let flag = Arc::new(WakeFlag::default());
        (flag.clone(), Waker::from(flag))
    }

    fn ready<F: Future>(f: Pin<&mut F>) -> bool {
        f.poll(&mut Context::from_waker(Waker::noop())).is_ready()
    }

    type Writing = Pin<Box<dyn Future<Output = bool>>>;

    thread_local! {
        static PARKED: RefCell<Option<Writing>> = const { RefCell::new(None) };
    }

    /// A waker that, when the last of it goes, drops the future in `PARKED`.
    struct DropsParked;

    #[allow(clippy::manual_noop_waker)]
    impl Wake for DropsParked {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for DropsParked {
        fn drop(&mut self) {
            drop(PARKED.with(|parked| parked.borrow_mut().take()));
        }
    }

    /// Guards against a waker being dropped while the lock is borrowed: what
    /// its drop runs may need the lock, here to take another waiter out of
    /// the queue.
    #[test]
    fn a_displaced_waker_is_dropped_with_the_lock_free() {
        let rw: &'static RwLock<()> = Box::leak(Box::new(RwLock::new(())));
        let reading = rw.try_read().unwrap();
        let mut first: Writing = Box::pin(async { rw.write().await.is_ok() });
        let mut second: Writing = Box::pin(async { rw.write().await.is_ok() });
        let waker = Waker::from(Arc::new(DropsParked));
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        drop(waker);
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        PARKED.with(|parked| *parked.borrow_mut() = Some(second));

        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(PARKED.with(|parked| parked.borrow().is_none()));
        drop(first);
        drop(reading);
    }

    #[test]
    fn a_writer_is_not_woken_while_a_reader_still_holds_the_lock() {
        let rw = RwLock::new(());
        let first = rw.try_read().unwrap();
        let second = rw.try_read().unwrap();
        let mut writer = Box::pin(rw.write());
        let (woken, waker) = flagged();
        assert!(writer
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());

        drop(first);
        assert!(
            !woken.0.load(Ordering::Relaxed),
            "the writer was woken for a lock a reader still holds"
        );
        drop(second);
        assert!(woken.0.load(Ordering::Relaxed));
        drop(writer);
    }

    #[test]
    fn a_woken_writer_blocks_barging_writers_and_readers() {
        let rw = RwLock::new(());
        let held = rw.try_write().unwrap();
        let mut writer = Box::pin(rw.write());
        let mut reader = Box::pin(rw.read());
        let (writer_woken, writer_waker) = flagged();
        let (reader_woken, reader_waker) = flagged();
        assert!(writer
            .as_mut()
            .poll(&mut Context::from_waker(&writer_waker))
            .is_pending());
        assert!(reader
            .as_mut()
            .poll(&mut Context::from_waker(&reader_waker))
            .is_pending());

        drop(held);
        assert!(writer_woken.0.load(Ordering::Relaxed));
        assert!(
            !reader_woken.0.load(Ordering::Relaxed),
            "the reader was woken before the writer ahead of it"
        );
        assert!(matches!(
            rw.try_write(),
            Err(GlommioError::WouldBlock(ResourceType::RwLock))
        ));
        assert!(matches!(
            rw.try_read(),
            Err(GlommioError::WouldBlock(ResourceType::RwLock))
        ));
        let Poll::Ready(Ok(writing)) = writer
            .as_mut()
            .poll(&mut Context::from_waker(&writer_waker))
        else {
            panic!("the woken writer was not granted the lock");
        };
        assert!(!reader_woken.0.load(Ordering::Relaxed));
        drop(writing);
        assert!(reader_woken.0.load(Ordering::Relaxed));
        assert!(ready(reader.as_mut()));
    }

    #[test]
    fn a_reader_queued_behind_a_writer_is_not_woken_past_it() {
        let rw = RwLock::new(());
        let reading = rw.try_read().unwrap();
        let mut w1 = Box::pin(rw.write());
        let mut w2 = Box::pin(rw.write());
        let mut r1 = Box::pin(rw.read());
        let (reader, reader_waker) = flagged();
        assert!(!ready(w1.as_mut()));
        assert!(!ready(w2.as_mut()));
        assert!(matches!(
            rw.try_read(),
            Err(GlommioError::WouldBlock(ResourceType::RwLock))
        ));
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&reader_waker))
            .is_pending());

        drop(w1);
        assert!(
            !reader.0.load(Ordering::Relaxed),
            "the reader was woken past the second writer queued before it"
        );
        drop(w2);
        assert!(
            reader.0.load(Ordering::Relaxed),
            "the reader was not woken once every writer ahead of it left"
        );
        assert!(ready(r1.as_mut()));
        drop(reading);
    }

    /// Guards against waking a queued writer concurrently with readers ahead
    /// of it or letting readers behind a queued writer jump past it in FIFO
    /// order.
    #[test]
    fn a_writer_behind_a_reader_keeps_its_fifo_place_ahead_of_later_readers() {
        let rw = RwLock::new(());
        let held = rw.try_write().unwrap();
        let mut r0 = Box::pin(rw.read());
        let mut w1 = Box::pin(rw.write());
        let mut r1 = Box::pin(rw.read());
        let (w1_woken, w1_waker) = flagged();
        let (r1_woken, r1_waker) = flagged();
        assert!(!ready(r0.as_mut()));
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(&w1_waker))
            .is_pending());
        assert!(r1
            .as_mut()
            .poll(&mut Context::from_waker(&r1_waker))
            .is_pending());

        drop(held);
        assert!(
            !w1_woken.0.load(Ordering::Relaxed),
            "writer should wait until leading readers finish"
        );
        assert!(
            !r1_woken.0.load(Ordering::Relaxed),
            "later reader should stay queued behind w1"
        );
        let Poll::Ready(reading) = r0.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("the first reader was not let in");
        };
        let reading = reading.unwrap();
        assert!(w1
            .as_mut()
            .poll(&mut Context::from_waker(&w1_waker))
            .is_pending());
        assert!(!r1_woken.0.load(Ordering::Relaxed));

        drop(reading);
        assert!(w1_woken.0.load(Ordering::Relaxed));
        assert!(!r1_woken.0.load(Ordering::Relaxed));
        let Poll::Ready(writing) = w1.as_mut().poll(&mut Context::from_waker(&w1_waker)) else {
            panic!("w1 must acquire before r1");
        };
        drop(writing.unwrap());
        assert!(r1_woken.0.load(Ordering::Relaxed));
        assert!(ready(r1.as_mut()));
    }

    /// Regression test for #192: overlapping reader loops must not starve a
    /// queued writer on a single-threaded cooperative executor.
    #[test]
    fn overlapping_readers_do_not_starve_a_queued_writer() {
        test_executor!(async move {
            let rw = Rc::new(RwLock::new(0usize));
            let writer_done = Rc::new(Cell::new(false));
            let reader_iters = Rc::new(Cell::new(0usize));

            let reader_one =
                crate::spawn_local(enclose! { (rw, writer_done, reader_iters) async move {
                    while !writer_done.get() {
                        let guard = rw.read().await.unwrap();
                        let seen = *guard;
                        reader_iters.set(reader_iters.get() + 1);
                        assert!(
                            reader_iters.get() < 50,
                            "writer was starved by overlapping readers (value still {seen})"
                        );
                        crate::executor().yield_task_queue_now().await;
                        drop(guard);
                    }
                }});

            let reader_two =
                crate::spawn_local(enclose! { (rw, writer_done, reader_iters) async move {
                    while !writer_done.get() {
                        let guard = rw.read().await.unwrap();
                        let seen = *guard;
                        reader_iters.set(reader_iters.get() + 1);
                        assert!(
                            reader_iters.get() < 50,
                            "writer was starved by overlapping readers (value still {seen})"
                        );
                        crate::executor().yield_task_queue_now().await;
                        drop(guard);
                    }
                }});

            crate::executor().yield_task_queue_now().await;
            {
                let mut guard = rw.write().await.unwrap();
                *guard = 1;
                writer_done.set(true);
            }

            reader_one.await;
            reader_two.await;
            assert_eq!(*rw.read().await.unwrap(), 1);
        });
    }

    /// Regression test for #192: even a single reader task that immediately
    /// loops back to `read().await` on the same poll after dropping its guard
    /// must not starve a queued writer.
    #[test]
    fn single_looping_reader_does_not_starve_a_queued_writer() {
        test_executor!(async move {
            let rw = Rc::new(RwLock::new(0usize));
            let writer_done = Rc::new(Cell::new(false));
            let reader_iters = Rc::new(Cell::new(0usize));

            let reader =
                crate::spawn_local(enclose! { (rw, writer_done, reader_iters) async move {
                    while !writer_done.get() {
                        let _guard = rw.read().await.unwrap();
                        reader_iters.set(reader_iters.get() + 1);
                        assert!(
                            reader_iters.get() < 20,
                            "writer was starved by a single looping reader"
                        );
                        crate::executor().yield_task_queue_now().await;
                    }
                }});

            crate::executor().yield_task_queue_now().await;
            {
                let mut guard = rw.write().await.unwrap();
                *guard = 7;
                writer_done.set(true);
            }

            reader.await;
            assert_eq!(*rw.read().await.unwrap(), 7);
        });
    }

    /// Guards against an inline waker dropping the first reader's guard and
    /// prematurely waking a queued writer while a sibling reader from the same
    /// batch is still woken and unpolled.
    #[test]
    fn inline_waker_dropping_guard_waits_for_sibling_woken_readers() {
        let rw = Rc::new(RwLock::new(1u32));
        let writing = rw.try_write().unwrap();
        let first_done = Rc::new(Cell::new(false));
        crate::test_utils::poll_on_wake(enclose! { (rw, first_done) async move {
            let guard = rw.read().await.unwrap();
            assert_eq!(*guard, 1);
            first_done.set(true);
        }});
        let mut second_reader = Box::pin(rw.read());
        let mut queued_writer = Box::pin(rw.write());
        let (second_flag, second_waker) = flagged();
        let (writer_flag, writer_waker) = flagged();

        assert!(second_reader
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending());
        assert!(queued_writer
            .as_mut()
            .poll(&mut Context::from_waker(&writer_waker))
            .is_pending());

        drop(writing);

        assert!(first_done.get());
        assert!(second_flag.0.load(Ordering::Relaxed));
        assert!(
            !writer_flag.0.load(Ordering::Relaxed),
            "writer was woken while second_reader from the leading batch was still woken"
        );

        let Poll::Ready(Ok(second_guard)) = second_reader
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
        else {
            panic!("second_reader must acquire the lock");
        };
        assert!(!writer_flag.0.load(Ordering::Relaxed));

        drop(second_guard);
        assert!(writer_flag.0.load(Ordering::Relaxed));
        let Poll::Ready(Ok(mut write_guard)) = queued_writer
            .as_mut()
            .poll(&mut Context::from_waker(&writer_waker))
        else {
            panic!("queued_writer must acquire once all leading readers finish");
        };
        *write_guard = 2;
        drop(write_guard);
        assert_eq!(*rw.try_read().unwrap(), 2);
        rw.close().unwrap();
    }

    struct Panics;

    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }

    /// Guards against a waker that panics leaving its waiter linked, so
    /// that dropping the waiter freed a node still in the queue.
    #[test]
    fn a_panicking_waker_leaves_no_waiter_linked() {
        let rw = RwLock::new(());
        let held = rw.try_write().unwrap();
        let mut waiter = Box::pin(rw.read());
        let mut writer = Box::pin(rw.write());
        let waker = Waker::from(Arc::new(Panics));
        assert!(waiter
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        assert!(!ready(writer.as_mut()));
        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(held)));
        assert!(released.is_err());
        drop(waiter);
        drop(writer);
        assert_eq!(
            glommio_core::__private::sync::rwlock_waiters_count(&rw.inner),
            0,
            "a dropped waiter is still linked"
        );
    }

    /// Guards against a panicking reader waker stranding the remaining readers
    /// already unlinked from the queue when a write guard is dropped.
    #[test]
    fn a_panicking_waker_still_wakes_the_remaining_readers() {
        let rw = RwLock::new(7);
        let held = rw.try_write().unwrap();
        let mut first = Box::pin(rw.read());
        let mut second = Box::pin(rw.read());
        let panics = Waker::from(Arc::new(Panics));
        let (woken, waker) = flagged();
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&panics))
            .is_pending());
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());

        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(held)));
        assert!(released.is_err());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the second reader was stranded after the first waker panicked"
        );
        let Poll::Ready(Ok(guard)) = second.as_mut().poll(&mut Context::from_waker(&waker)) else {
            panic!("the second reader could not acquire the lock");
        };
        assert_eq!(*guard, 7);
        drop(guard);
        drop(first);
    }

    /// Guards against `close` stranding remaining waiters when an earlier
    /// waiter's waker panics.
    #[test]
    fn close_still_wakes_remaining_waiters_when_one_panics() {
        let rw = RwLock::new(());
        let guard = rw.try_write().unwrap();
        let mut first = Box::pin(rw.write());
        let mut second = Box::pin(rw.write());
        let mut third = Box::pin(rw.write());
        let panics = Waker::from(Arc::new(Panics));
        let (woken, waker) = flagged();
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(&panics))
            .is_pending());
        assert!(third
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());

        drop(guard);
        let closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rw.close()));
        assert!(closed.is_err());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the third waiter was never woken by close"
        );
        assert!(matches!(
            third.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(GlommioError::Closed(ResourceType::RwLock)))
        ));
    }

    /// Guards against a panicking reader waker aborting the process when a
    /// write guard drops during stack unwinding.
    #[test]
    fn a_panicking_waker_during_unwinding_wakes_waiters_without_aborting() {
        let rw = RwLock::new(11u32);
        let held = rw.try_write().unwrap();
        let mut first = Box::pin(rw.read());
        let mut second = Box::pin(rw.read());
        let panics = Waker::from(Arc::new(Panics));
        let (woken, waker) = flagged();
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&panics))
            .is_pending());
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());

        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = held;
            panic!("outer panic");
        }))
        .expect_err("the outer panic was swallowed");
        assert_eq!(
            err.downcast_ref::<&'static str>().copied(),
            Some("outer panic")
        );
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the second reader was never woken during unwinding"
        );
        let Poll::Ready(Ok(guard)) = second.as_mut().poll(&mut Context::from_waker(&waker)) else {
            panic!("the second reader could not acquire the lock");
        };
        assert_eq!(*guard, 11);
        drop(guard);
        drop(first);
        rw.close().unwrap();
    }

    thread_local! {
        static WATCHED: RefCell<Option<Rc<RwLock<()>>>> = const { RefCell::new(None) };
    }

    struct LooksAtTheLock;

    impl Wake for LooksAtTheLock {
        fn wake(self: Arc<Self>) {
            WATCHED.with(|l| l.borrow().as_ref().unwrap().is_closed());
        }
    }

    /// Guards against waking while the lock is still borrowed, which made a
    /// waker that looks at the lock panic.
    #[test]
    fn a_waker_can_look_at_the_lock() {
        let rw = Rc::new(RwLock::new(()));
        WATCHED.with(|l| *l.borrow_mut() = Some(rw.clone()));
        let waker = Waker::from(Arc::new(LooksAtTheLock));
        let mut cx = Context::from_waker(&waker);

        let writing = rw.try_write().unwrap();
        let mut reader = Box::pin(rw.read());
        assert!(reader.as_mut().poll(&mut cx).is_pending());
        drop(writing);
        assert!(reader.as_mut().poll(&mut cx).is_ready());
        drop(reader);

        let reading = rw.try_read().unwrap();
        let mut writer = Box::pin(rw.write());
        assert!(writer.as_mut().poll(&mut cx).is_pending());
        drop(reading);
        assert!(writer.as_mut().poll(&mut cx).is_ready());
        drop(writer);

        WATCHED.with(|l| l.borrow_mut().take());
    }

    /// Guards against `RwLockReadGuard::drop` holding its `Ref` on the value
    /// across `wake_all`, which made an inline waker polling a waiting writer
    /// panic with `BorrowMutError` and leak the writer count.
    #[test]
    fn a_writer_polled_inside_read_guard_drop_acquires_the_lock() {
        let rw = Rc::new(RwLock::new(1u32));
        let reading = rw.try_read().unwrap();
        let done = Rc::new(Cell::new(false));
        crate::test_utils::poll_on_wake(enclose! { (rw, done) async move {
            let mut writing = rw.write().await.unwrap();
            *writing = 2;
            done.set(true);
        }});
        assert!(!done.get());

        drop(reading);

        assert!(done.get());
        assert_eq!(*rw.try_read().unwrap(), 2);
        rw.close().unwrap();
    }

    /// Guards against `RwLockWriteGuard::drop` holding its `RefMut` on the
    /// value across `wake_all`, which made an inline waker polling a waiting
    /// reader panic with `BorrowError` and leak the reader count.
    #[test]
    fn a_reader_polled_inside_write_guard_drop_acquires_the_lock() {
        let rw = Rc::new(RwLock::new(1u32));
        let mut writing = rw.try_write().unwrap();
        *writing = 9;
        let seen = Rc::new(Cell::new(None));
        crate::test_utils::poll_on_wake(enclose! { (rw, seen) async move {
            let reading = rw.read().await.unwrap();
            seen.set(Some(*reading));
        }});
        assert_eq!(seen.get(), None);

        drop(writing);

        assert_eq!(seen.get(), Some(9));
        rw.close().unwrap();
    }

    /// Guards against `RwLockWriteGuard::drop` holding its `RefMut` on the
    /// value across `wake_all`, which made an inline waker polling a waiting
    /// writer panic with `BorrowMutError` and leak the writer count.
    #[test]
    fn a_writer_polled_inside_write_guard_drop_acquires_the_lock() {
        let rw = Rc::new(RwLock::new(1u32));
        let writing = rw.try_write().unwrap();
        let done = Rc::new(Cell::new(false));
        crate::test_utils::poll_on_wake(enclose! { (rw, done) async move {
            let mut next = rw.write().await.unwrap();
            *next = 5;
            done.set(true);
        }});
        assert!(!done.get());

        drop(writing);

        assert!(done.get());
        assert_eq!(*rw.try_read().unwrap(), 5);
        rw.close().unwrap();
    }

    #[test]
    fn dropping_a_woken_waiter_wakes_the_next() {
        let rw = RwLock::new(());
        let guard = rw.try_write().unwrap();
        let mut first = Box::pin(rw.write());
        let mut second = Box::pin(rw.write());
        let (flag, waker) = flagged();
        let mut cx = Context::from_waker(&waker);
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());

        drop(guard);
        drop(first);

        assert!(
            flag.0.load(Ordering::Relaxed),
            "the second waiter was never woken"
        );
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }

    #[test]
    fn close_wakes_every_waiter() {
        let rw = RwLock::new(());
        let guard = rw.try_write().unwrap();
        let mut first = Box::pin(rw.write());
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        let mut rest = [Box::pin(rw.write()), Box::pin(rw.write())];
        let flags = rest.each_mut().map(|waiter| {
            let (flag, waker) = flagged();
            assert!(waiter
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            flag
        });

        drop(guard);
        rw.close().unwrap();

        for flag in flags {
            assert!(
                flag.0.load(Ordering::Relaxed),
                "a waiter was never woken by close"
            );
        }
    }

    #[test]
    fn test_close_w() {
        test_executor!(async move {
            let rc = Rc::new(RwLock::new(1));
            let rc2 = rc.clone();

            crate::spawn_local(async move {
                let _lock = rc2.write().await.unwrap();
                assert!(rc2.close().is_err());
            })
            .await;
        });
    }

    #[test]
    fn test_close_r() {
        test_executor!(async move {
            let rc = Rc::new(RwLock::new(1));
            let rc2 = rc.clone();

            crate::spawn_local(async move {
                let _lock = rc2.read().await.unwrap();
                assert!(rc2.close().is_err());
            })
            .await;
        });
    }

    #[test]
    fn test_global_lock() {
        test_executor!(async move {
            let rc = Rc::new(RwLock::new(0));
            let rc2 = rc.clone();

            let s = Rc::new(Semaphore::new(0));
            let s2 = s.clone();

            let mut fibers = Vec::new();
            fibers.push(crate::spawn_local(async move {
                let mut lock = rc2.write().await.unwrap();

                for _ in 0..10 {
                    crate::executor().yield_task_queue_now().await;
                    let tmp = *lock;
                    *lock -= 1;
                    crate::executor().yield_task_queue_now().await;
                    *lock = tmp + 1;
                }

                s2.signal(1);
            }));

            for _ in 0..5 {
                let rc3 = rc.clone();

                fibers.push(crate::spawn_local(async move {
                    let lock = rc3.read().await.unwrap();
                    assert!(*lock == 0 || *lock == 10);

                    crate::executor().yield_task_queue_now().await;
                }));
            }

            join_all(fibers).await;
            s.acquire(1).await.unwrap();
            let lock = rc.read().await.unwrap();
            assert_eq!(*lock, 10);
        });
    }

    #[test]
    fn test_local_lock() {
        test_executor!(async move {
            let rc = Rc::new(RwLock::new(0));
            let rc2 = rc.clone();

            let s = Rc::new(Semaphore::new(0));
            let s2 = s.clone();

            let mut fibers = Vec::new();
            fibers.push(crate::spawn_local(async move {
                for _ in 0..10 {
                    let mut lock = rc2.write().await.unwrap();
                    let tmp = *lock;
                    *lock -= 1;

                    crate::executor().yield_task_queue_now().await;

                    *lock = tmp + 1;
                }

                s2.signal(1);
            }));

            for _ in 0..5 {
                let rc3 = rc.clone();

                fibers.push(crate::spawn_local(async move {
                    let lock = rc3.read().await.unwrap();
                    assert!(*lock >= 0);

                    crate::executor().yield_task_queue_now().await;
                }));
            }

            join_all(fibers).await;
            s.acquire(1).await.unwrap();
            let lock = rc.read().await.unwrap();
            assert_eq!(*lock, 10);
        });
    }

    #[test]
    fn test_ping_pong() {
        test_executor!(async move {
            const ITERATIONS: i32 = 10;

            let ball = Rc::new(RwLock::new(0));
            let ball2 = ball.clone();
            let ball3 = ball.clone();

            let mut fibers = Vec::new();

            let pinger = crate::spawn_local(async move {
                let mut prev = -1;
                loop {
                    //give a room for other fibers to participate
                    crate::executor().yield_task_queue_now().await;

                    let mut lock = ball2.write().await.unwrap();
                    if *lock == ITERATIONS {
                        break;
                    }

                    if *lock % 2 == 0 {
                        *lock += 1;

                        if prev >= 0 {
                            assert_eq!(prev + 2, *lock);
                        }

                        prev = *lock;
                    }
                }
            });

            let ponger = crate::spawn_local(async move {
                let mut prev = -1;
                loop {
                    //give a room for other fibers to participate
                    crate::executor().yield_task_queue_now().await;

                    let mut lock = ball3.write().await.unwrap();
                    if *lock == ITERATIONS {
                        break;
                    }

                    if *lock % 2 == 1 {
                        *lock += 1;

                        if prev >= 0 {
                            assert_eq!(prev + 2, *lock);
                        }

                        prev = *lock;
                    }
                }
            });

            fibers.push(pinger);
            fibers.push(ponger);

            for _ in 0..12 {
                let ball = ball.clone();
                let reader = crate::spawn_local(async move {
                    let mut prev = -1;
                    loop {
                        //give a room for other fibers to participate
                        crate::executor().yield_task_queue_now().await;
                        let lock = ball.read().await.unwrap();

                        if *lock == ITERATIONS {
                            break;
                        }

                        assert!(prev <= *lock);
                        prev = *lock;
                    }
                });
                fibers.push(reader);
            }

            join_all(fibers).await;
        });
    }

    #[test]
    fn test_try_write() {
        test_executor!(async move {
            let lock = RwLock::new(());
            let read_guard = lock.read().await.unwrap();

            let write_result = lock.try_write();
            match write_result {
                Err(GlommioError::WouldBlock(ResourceType::RwLock)) => (),
                Ok(_) => unreachable!("try_write should not succeed while read_guard is in scope"),
                Err(_) => unreachable!("unexpected error"),
            }

            drop(read_guard);
        });
    }

    #[test]
    fn test_try_read() {
        test_executor!(async move {
            let lock = RwLock::new(());
            let read_guard = lock.write().await.unwrap();

            let write_result = lock.try_read();
            match write_result {
                Err(GlommioError::WouldBlock(ResourceType::RwLock)) => (),
                Ok(_) => unreachable!("try_read should not succeed while read_guard is in scope"),
                Err(_) => unreachable!("unexpected error"),
            }

            drop(read_guard);
        });
    }

    #[test]
    fn test_into_inner() {
        let lock = RwLock::new(NonCopy(10));
        assert_eq!(lock.into_inner().unwrap(), NonCopy(10));
    }

    #[test]
    fn test_into_inner_drop() {
        struct Foo(Rc<RefCell<usize>>);

        impl Drop for Foo {
            fn drop(&mut self) {
                *self.0.borrow_mut() += 1;
            }
        }

        let num_drop = Rc::new(RefCell::new(0));
        let lock = RwLock::new(Foo(num_drop.clone()));
        assert_eq!(*num_drop.borrow(), 0);

        {
            let _inner = lock.into_inner().unwrap();
            assert_eq!(*_inner.0.borrow(), 0);
        }

        assert_eq!(*num_drop.borrow(), 1);
    }

    #[test]
    fn test_into_inner_close() {
        let lock = RwLock::new(());
        lock.close().unwrap();

        assert!(lock.is_closed());
        let into_inner_result = lock.into_inner();
        match into_inner_result {
            Err(_) => (),
            Ok(_) => panic!("into_inner of closed lock is Ok"),
        }
    }

    #[test]
    fn test_get_mut() {
        let mut lock = RwLock::new(NonCopy(10));
        *lock.get_mut().unwrap() = NonCopy(20);
        assert_eq!(lock.into_inner().unwrap(), NonCopy(20));
    }

    #[test]
    fn test_get_mut_close() {
        let mut lock = RwLock::new(());
        lock.close().unwrap();

        assert!(lock.is_closed());
        let get_mut_result = lock.get_mut();
        match get_mut_result {
            Err(_) => (),
            Ok(_) => panic!("get_mut of closed lock is Ok"),
        }
    }

    #[test]
    fn rwlock_overflow() {
        let ex = LocalExecutor::default();

        let lock = Rc::new(RwLock::new(()));
        let c_lock = lock.clone();

        let cond = Rc::new(RefCell::new(0));
        let c_cond = cond.clone();

        let semaphore = Rc::new(Semaphore::new(0));
        let c_semaphore = semaphore.clone();

        ex.run(async move {
            crate::spawn_local(async move {
                c_semaphore.acquire(1).await.unwrap();

                let _g = c_lock.read().await.unwrap();
                *c_cond.borrow_mut() = 1;

                wait_on_cond!(c_cond, 2);

                for _ in 0..100 {
                    Timer::new(Duration::from_micros(100)).await;
                }

                let waiters_count =
                    glommio_core::__private::sync::rwlock_waiters_count(&c_lock.inner);

                assert_eq!(waiters_count, 1);
            })
            .detach();

            semaphore.signal(1);
            wait_on_cond!(cond, 1);
            *cond.borrow_mut() = 2;
            let _ = lock.write().await.unwrap();
        })
    }

    #[test]
    fn rwlock_reentrant() {
        let ex = LocalExecutor::default();
        ex.run(async {
            let lock = RwLock::new(());
            let _guard = lock.write().await.unwrap();
            assert!(lock.try_write().is_err());
        });
    }
}
