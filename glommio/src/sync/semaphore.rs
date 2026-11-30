//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
use crate::{
    error::{GlommioError, ResourceType},
    sync::wait_queue::{wake_all, Pick, WaitNode, WaitQueue, Wakers},
};
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pin_project::{pin_project, pinned_drop};
use std::rc::Rc;

type Result<T> = crate::error::Result<T, ()>;

/// A future waiting for units. Its node carries how many it waits for.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
struct Waiter<'a> {
    #[pin]
    node: WaitNode<u64>,
    semaphore: &'a Semaphore,
}

impl<'a> Waiter<'a> {
    fn new(units: u64, semaphore: &'a Semaphore) -> Waiter<'a> {
        Waiter {
            node: WaitNode::new(units),
            semaphore,
        }
    }
}

#[pinned_drop]
impl PinnedDrop for Waiter<'_> {
    /// A waiter that was woken and goes without taking its units passes the
    /// wakeup on. One still waiting leaves the queue: a waiter only ever
    /// parks in its own semaphore's queue.
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if this.node.is_woken() {
            process_wakes(this.semaphore, 0);
        } else if this.node.is_parked() {
            let mut state = this.semaphore.state.borrow_mut();
            unsafe { state.waiters.cancel(this.node.as_ref()) };
        }
    }
}

impl Future for Waiter<'_> {
    type Output = Result<()>;

    /// A waiter only ever parks in its own semaphore's queue, which is what
    /// taking it out of that queue relies on.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let node = this.node.as_ref();
        let mut sem_state = this.semaphore.state.borrow_mut();

        let was_woken = node.take_woken();
        match sem_state.try_acquire(*node.tag()) {
            Err(x) => {
                unsafe { sem_state.waiters.cancel(node) };
                Poll::Ready(Err(x))
            }
            Ok(true) => {
                unsafe { sem_state.waiters.cancel(node) };
                Poll::Ready(Ok(()))
            }
            Ok(false) => {
                let displaced = sem_state.waiters.park(node, cx.waker());
                drop(sem_state);
                drop(displaced);
                if was_woken {
                    process_wakes(this.semaphore, 0);
                }
                Poll::Pending
            }
        }
    }
}

#[derive(Debug)]
struct SemaphoreState {
    avail: u64,
    closed: bool,
    waiters: WaitQueue<u64>,
}

impl SemaphoreState {
    fn new(avail: u64) -> Self {
        SemaphoreState {
            avail,
            closed: false,
            waiters: WaitQueue::new(),
        }
    }

    fn available(&self) -> u64 {
        self.avail
    }

    fn try_acquire(&mut self, units: u64) -> Result<bool> {
        if self.closed {
            return Err(GlommioError::Closed(ResourceType::Semaphore {
                requested: units,
                available: self.avail,
            }));
        }

        if self.avail >= units {
            self.avail -= units;
            return Ok(true);
        }
        Ok(false)
    }

    /// Unlinks every waiter and returns their wakers, to be woken once the
    /// state is no longer borrowed.
    #[must_use = "the waiters are unlinked but not woken until these are called"]
    fn close(&mut self) -> Wakers {
        self.closed = true;

        let mut wakers = Wakers::new();
        self.waiters.dismiss_all(&mut wakers);
        wakers
    }

    fn signal(&mut self, units: u64) {
        self.avail += units;
    }
}

/// The permit is A RAII-friendly way to acquire semaphore resources.
///
/// Resources are held while the Permit is alive, and released when the
/// permit is dropped.
#[derive(Debug)]
#[must_use = "units are only held while the permit is alive. If unused then semaphore will \
              immediately release units"]
pub struct Permit<'a> {
    units: u64,
    sem: &'a Semaphore,
}

/// The static permit is A RAII-friendly way to acquire semaphore resources in
/// long-lived operations that require a static lifetime.
///
/// Resources are held while the Permit is alive, and released when the
/// permit is dropped.
#[derive(Debug)]
#[must_use = "units are only held while the permit is alive. If unused then semaphore will \
              immediately release units"]
pub struct StaticPermit {
    units: u64,
    sem: Rc<Semaphore>,
}

impl<'a> Permit<'a> {
    fn new(units: u64, sem: &'a Semaphore) -> Permit<'a> {
        Permit { units, sem }
    }
}

impl StaticPermit {
    fn new(units: u64, sem: Rc<Semaphore>) -> StaticPermit {
        StaticPermit { units, sem }
    }

    /// Closes the underlying semaphore that originated this permit.
    pub fn close(&self) {
        self.sem.close()
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        process_wakes(self.sem, self.units);
    }
}

impl Drop for StaticPermit {
    fn drop(&mut self) {
        process_wakes(&self.sem, self.units);
    }
}

/// Wakes the waiters the available units can satisfy, front to back. Each is
/// unlinked before any is woken, and woken only once the state is no longer
/// borrowed, so a waker can neither leave its waiter linked nor find the
/// semaphore borrowed.
fn process_wakes(sem: &Semaphore, units: u64) {
    let mut wakers = Wakers::new();
    {
        let mut state = sem.state.borrow_mut();
        state.signal(units);

        let mut available_units = state.avail;
        state.waiters.wake_while(
            |&units| {
                if available_units == 0 {
                    Pick::Stop
                } else if units <= available_units {
                    available_units -= units;
                    Pick::Wake
                } else {
                    Pick::Skip
                }
            },
            &mut wakers,
        );
    }
    wake_all(wakers);
}

/// An implementation of semaphore that doesn't use helper threads,
/// condition variables, and is friendly to single-threaded execution.
#[derive(Debug)]
pub struct Semaphore {
    state: RefCell<SemaphoreState>,
}

impl Semaphore {
    /// Creates a new semaphore with the specified amount of units
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::Semaphore;
    ///
    /// let _ = Semaphore::new(1);
    /// ```
    pub fn new(avail: u64) -> Semaphore {
        Semaphore {
            state: RefCell::new(SemaphoreState::new(avail)),
        }
    }

    /// Returns the amount of units currently available in this semaphore
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::Semaphore;
    ///
    /// let sem = Semaphore::new(1);
    /// assert_eq!(sem.available(), 1);
    /// ```
    pub fn available(&self) -> u64 {
        self.state.borrow().available()
    }

    /// Suspends until a permit can be acquired with the specified amount of
    /// units.
    ///
    /// Returns Err() if the semaphore is closed during the wait.
    ///
    /// Similar to [`acquire_static_permit`], except that it requires the permit
    /// never to be passed to contexts that require a static lifetime. As
    /// this is cheaper than [`acquire_static_permit`], it is useful in
    /// situations where the permit tracks an asynchronous operation whose
    /// lifetime is simple and well-defined.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, LocalExecutor};
    ///
    /// let sem = Semaphore::new(1);
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     {
    ///         let permit = sem.acquire_permit(1).await.unwrap();
    ///         // once it is dropped it can be acquired again
    ///         // going out of scope will drop
    ///     }
    ///     let _guard = sem.acquire_permit(1).await.unwrap();
    /// });
    /// ```
    ///
    /// [`acquire_static_permit`]: Semaphore::acquire_static_permit
    pub async fn acquire_permit(&self, units: u64) -> Result<Permit<'_>> {
        self.acquire(units).await?;
        Ok(Permit::new(units, self))
    }

    /// Suspends until a permit can be acquired with the specified amount of
    /// units.
    ///
    /// Returns Err() if the semaphore is closed during the wait.
    ///
    /// Similar to [`acquire_permit`], except that it requires the semaphore to
    /// be contained in an [`Rc`]. This is useful in situations where the
    /// permit tracks a long-lived asynchronous operation whose lifetime is
    /// complex.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, timer::sleep, LocalExecutor};
    /// use std::{rc::Rc, time::Duration};
    ///
    /// let sem = Rc::new(Semaphore::new(1));
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     {
    ///         let permit = sem.acquire_static_permit(1).await.unwrap();
    ///         glommio::spawn_local(async move {
    ///             let _guard = permit;
    ///             sleep(Duration::from_secs(1)).await;
    ///         })
    ///         .detach();
    ///         // once it is dropped it can be acquired again
    ///         // going out of scope will drop
    ///     }
    ///     let _guard = sem.acquire_permit(1).await.unwrap();
    /// });
    /// ```
    ///
    /// [`acquire_permit`]: Semaphore::acquire_permit
    /// [`Rc`]: https://doc.rust-lang.org/std/rc/struct.Rc.html
    pub async fn acquire_static_permit(self: &Rc<Self>, units: u64) -> Result<StaticPermit> {
        self.acquire(units).await?;
        Ok(StaticPermit::new(units, self.clone()))
    }

    /// Acquires the specified amount of units from this semaphore.
    ///
    /// The caller is then responsible to release units. Whenever possible,
    /// prefer acquire_permit().
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, LocalExecutor};
    ///
    /// let sem = Semaphore::new(1);
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     sem.acquire(1).await.unwrap();
    ///     sem.signal(1); // Has to be signaled explicitly. Be careful
    /// });
    /// ```
    pub async fn acquire(&self, units: u64) -> Result<()> {
        let waiter = {
            let mut state = self.state.borrow_mut();
            // Try acquiring first without paying the price to construct a waker.
            // If that fails then we construct a waker and wait on it.
            if state.waiters.is_empty() && state.try_acquire(units)? {
                return Ok(());
            }
            Waiter::new(units, self)
        };

        waiter.await
    }

    /// Acquires the given number of units, if they are available, and
    /// returns immediately, with the value true,
    /// reducing the number of available units by the given amount.
    ///
    /// If insufficient units are available then this method will return
    /// immediately with the value `false` and the number of available
    /// permits is unchanged.
    ///
    /// This method does not suspend.
    ///
    /// The caller is then responsible to release units. Whenever possible,
    /// prefer [`try_acquire_permit`].
    ///
    /// # Errors
    ///
    /// If semaphore is closed `Err(io::Error(BrokenPipe))` will be returned.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, LocalExecutor};
    ///
    /// let sem = Semaphore::new(1);
    ///
    /// let ex = LocalExecutor::default();
    ///
    /// ex.run(async move {
    ///     assert!(sem.try_acquire(1).unwrap());
    ///     sem.signal(1); // Has to be signaled explicitly. Be careful
    /// });
    /// ```
    ///
    /// [`try_acquire_permit`]: Semaphore::try_acquire_permit
    pub fn try_acquire(&self, units: u64) -> Result<bool> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(true);
        }

        Ok(false)
    }

    /// Acquires the given number of units, if they are available, and
    /// returns immediately, with the RAAI guard,
    /// reducing the number of available units by the given amount.
    ///
    /// The [`Permit`] is bound to the lifetime of the current reference of this
    /// semaphore. If you need it to live longer, consider using
    /// [`try_acquire_static_permit`].
    ///
    /// If insufficient units are available then this method will return
    /// `Err` and the number of available permits is unchanged.
    ///
    /// This method does not suspend.
    ///
    /// # Errors
    ///  If semaphore is closed
    /// `Err(GlommioError::Closed(ResourceType::Semaphore { .. }))` will be
    /// returned.  If semaphore does not have sufficient amount of units
    ///  ```ignore
    ///  Err(GlommioError::WouldBlock(ResourceType::Semaphore {
    ///      requested: u64,
    ///      available: u64
    ///  }))
    ///  ```
    ///  will be returned.
    ///
    /// # Examples
    ///
    /// ```
    /// # use glommio::{sync::Semaphore, LocalExecutor};
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let sem = Semaphore::new(1);
    /// let permit = sem.try_acquire_permit(1).unwrap();
    /// let permit2 = sem.try_acquire_permit(1).unwrap_err();
    /// # });
    /// ```
    /// [`Permit`]: Permit
    /// [`try_acquire_static_permit`]: Semaphore::try_acquire_static_permit
    pub fn try_acquire_permit(&self, units: u64) -> Result<Permit<'_>> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(Permit::new(units, self));
        }
        Err(GlommioError::WouldBlock(ResourceType::Semaphore {
            requested: units,
            available: state.available(),
        }))
    }

    /// Acquires the given number of units, if they are available, and
    /// returns immediately, with the RAII guard,
    /// reducing the number of available units by the given amount.
    ///
    /// This function returns a [`StaticPermit`]
    /// and is suitable for `'static` contexts. If your lifetimes are simple,
    /// and you don't need the permit to outlive your context, consider using
    /// [`try_acquire_permit`] instead.
    ///
    /// If insufficient units are available then this method will return
    /// `Err` and the number of available permits is unchanged.
    ///
    /// This method does not suspend.
    ///
    /// # Errors
    ///  If semaphore is closed
    /// `Err(GlommioError::Closed(ResourceType::Semaphore { .. }))` will be
    /// returned.  If semaphore does not have sufficient amount of units
    ///  ```ignore
    ///  Err(GlommioError::WouldBlock(ResourceType::Semaphore {
    ///      requested: u64,
    ///      available: u64
    ///  }))
    ///  ```
    ///  will be returned.
    ///
    /// # Examples
    ///
    /// ```
    /// # use glommio::{sync::Semaphore, LocalExecutor};
    /// # use std::rc::Rc;
    /// # let ex = LocalExecutor::default();
    /// # ex.run(async move {
    /// let sem = Rc::new(Semaphore::new(1));
    /// let permit = sem.try_acquire_static_permit(1).unwrap();
    /// let permit2 = sem.try_acquire_static_permit(1).unwrap_err();
    /// # });
    /// ```
    /// [`StaticPermit`]: StaticPermit
    /// [`try_acquire_permit`]: Semaphore::try_acquire_permit
    pub fn try_acquire_static_permit(self: &Rc<Self>, units: u64) -> Result<StaticPermit> {
        let mut state = self.state.borrow_mut();

        if state.waiters.is_empty() && state.try_acquire(units)? {
            return Ok(StaticPermit::new(units, self.clone()));
        }
        Err(GlommioError::WouldBlock(ResourceType::Semaphore {
            requested: units,
            available: state.available(),
        }))
    }

    /// Signals the semaphore to release the specified amount of units.
    ///
    /// This needs to be paired with a call to [`Semaphore::acquire()`]. You
    /// should not call this if the units were acquired with
    /// [`Semaphore::acquire_permit()`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, LocalExecutor};
    ///
    /// let sem = Semaphore::new(0);
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     // Note that we can signal to expand to more units than the original capacity had.
    ///     sem.signal(1);
    ///     sem.acquire(1).await.unwrap();
    /// });
    /// ```
    pub fn signal(&self, units: u64) {
        process_wakes(self, units);
    }

    /// Closes the semaphore
    ///
    /// All existing waiters will return `Err()`, and no new waiters are
    /// allowed.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::{sync::Semaphore, LocalExecutor};
    ///
    /// let sem = Semaphore::new(0);
    ///
    /// let ex = LocalExecutor::default();
    /// ex.run(async move {
    ///     // Note that we can signal to expand to more units than the original capacity had.
    ///     sem.close();
    ///     if let Ok(_) = sem.acquire(1).await {
    ///         panic!("a closed semaphore should have errored");
    ///     }
    /// });
    /// ```
    pub fn close(&self) {
        let wakers = self.state.borrow_mut().close();
        wake_all(wakers);
    }

    /// Whether the semaphore has been closed, by [`close`] or by
    /// [`StaticPermit::close`]. A closed semaphore stays closed: every
    /// acquisition fails, and signalling units does not reopen it.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::sync::Semaphore;
    ///
    /// let sem = Semaphore::new(1);
    /// assert!(!sem.is_closed());
    /// sem.close();
    /// assert!(sem.is_closed());
    /// ```
    /// [`close`]: Semaphore::close
    pub fn is_closed(&self) -> bool {
        self.state.borrow().closed
    }
}

impl Drop for Semaphore {
    fn drop(&mut self) {
        assert!(self.state.borrow().waiters.is_empty());
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        enclose,
        timer::{sleep, Timer},
        LocalExecutor,
    };

    use futures_lite::future::or;
    use std::{
        cell::Cell,
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Wake, Waker},
        time::{Duration, Instant},
    };

    #[test]
    fn semaphore_acquisition_for_zero_unit_works() {
        make_shared_var!(Semaphore::new(1), sem1);

        test_executor!(async move {
            sem1.acquire(0).await.unwrap();
        });
    }

    #[test]
    fn permit_raii_works() {
        test_executor!(async move {
            let sem = Rc::new(Semaphore::new(0));
            let exec = Rc::new(Cell::new(0));

            let t1 = crate::spawn_local(enclose! { (sem, exec) async move {
                exec.set(exec.get() + 1);
                let _g = sem.acquire_permit(1).await.unwrap();
            }});
            let t2 = crate::spawn_local(enclose! { (sem, exec) async move {
                exec.set(exec.get() + 1);
                let _g = sem.acquire_permit(1).await.unwrap();
            }});

            // For this last one, use the static version. Move around and sleep a bit first
            let t3 = crate::spawn_local(enclose! { (sem, exec) async move {
                exec.set(exec.get() + 1);
                let g = sem.acquire_static_permit(1).await.unwrap();
                crate::spawn_local(async move {
                    let _g = g;
                    sleep(Duration::from_secs(1)).await;
                }).await
            }});

            // Wait for all permits to try and acquire, then unleash the gates.
            while exec.get() != 3 {
                crate::executor().yield_task_queue_now().await;
            }
            sem.signal(1);

            t3.await;
            t2.await;
            t1.await;
            sleep(Duration::from_secs(2)).await;
            assert_eq!(sem.available(), 1);
        });
    }

    #[test]
    fn explicit_signal_unblocks_waiting_semaphore() {
        make_shared_var!(Semaphore::new(0), sem1, sem2);
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(
            async move {
                {
                    wait_on_cond!(exec1, 1);
                    let _g = sem1.acquire_permit(1).await.unwrap();
                    update_cond!(exec1, 2);
                }
            },
            async move {
                update_cond!(exec2, 1);
                sem2.signal(1);
                wait_on_cond!(exec2, 2, 1);
            }
        );
    }

    #[test]
    fn explicit_signal_unblocks_many_wakers() {
        make_shared_var!(Semaphore::new(0), sem1, sem2, sem3);

        test_executor!(
            async move {
                sem1.acquire(1).await.unwrap();
            },
            async move {
                sem2.acquire(1).await.unwrap();
            },
            async move {
                sem3.signal(2);
            }
        );
    }

    #[test]
    fn broken_semaphore_returns_the_right_error() {
        test_executor!(async move {
            let sem = Semaphore::new(0);
            sem.close();
            match sem.acquire(0).await {
                Ok(_) => panic!("Should have failed"),
                Err(e) => match e {
                    GlommioError::Closed(ResourceType::Semaphore { .. }) => {}
                    _ => panic!("Wrong Error"),
                },
            }
        });
    }

    #[test]
    fn try_acquire_sufficient_units() {
        let sem = Semaphore::new(42);
        assert!(sem.try_acquire(24).unwrap());
    }

    #[test]
    fn try_acquire_permit_sufficient_units() {
        let sem = Semaphore::new(42);
        let _ = sem.try_acquire_permit(24).unwrap();
    }

    #[test]
    fn try_acquire_insufficient_units() {
        let sem = Semaphore::new(42);
        assert!(!sem.try_acquire(62).unwrap());
    }

    #[test]
    fn try_acquire_permit_insufficient_units() {
        let sem = Semaphore::new(42);
        let result = sem.try_acquire_permit(62);
        assert!(result.is_err());

        let err = result.err().unwrap();
        if !matches!(
            err,
            GlommioError::WouldBlock(ResourceType::Semaphore { .. })
        ) {
            panic!("Incorrect error type is returned from try_acquire_permit method");
        }
    }

    #[test]
    fn try_acquire_static_permit_sufficient_units() {
        let sem = Rc::new(Semaphore::new(42));
        let _ = sem.try_acquire_static_permit(24).unwrap();
    }

    #[test]
    fn try_acquire_static_permit_insufficient_units() {
        let sem = Rc::new(Semaphore::new(42));
        let result = sem.try_acquire_static_permit(62);
        assert!(result.is_err());

        let err = result.err().unwrap();
        if !matches!(
            err,
            GlommioError::WouldBlock(ResourceType::Semaphore { .. })
        ) {
            panic!("Incorrect error type is returned from try_acquire_permit method");
        }
    }

    #[test]
    fn try_acquire_semaphore_is_closed() {
        let sem = Semaphore::new(42);
        sem.close();

        let result = sem.try_acquire(24);
        assert!(result.is_err());

        let err = result.err().unwrap();
        if !matches!(err, GlommioError::Closed(ResourceType::Semaphore { .. })) {
            panic!("Incorrect error type is returned from try_acquire method");
        }
    }

    #[test]
    fn a_semaphore_reports_closed_once_closed_and_stays_closed() {
        let sem = Semaphore::new(1);
        assert!(!sem.is_closed());
        sem.close();
        assert!(sem.is_closed());
        sem.signal(1);
        assert!(sem.is_closed());
    }

    #[test]
    fn closing_through_a_static_permit_closes_its_semaphore() {
        let sem = Rc::new(Semaphore::new(1));
        let permit = sem.try_acquire_static_permit(1).unwrap();
        assert!(!sem.is_closed());
        permit.close();
        assert!(sem.is_closed());
    }

    #[test]
    fn try_acquire_permit_semaphore_is_closed() {
        let sem = Semaphore::new(42);
        sem.close();

        let result = sem.try_acquire_permit(24);
        assert!(result.is_err());

        let err = result.err().unwrap();
        if !matches!(err, GlommioError::Closed(ResourceType::Semaphore { .. })) {
            panic!("Incorrect error type is returned from try_acquire_permit method");
        }
    }

    #[test]
    #[should_panic]
    fn broken_semaphore_if_close_happens_first() {
        make_shared_var!(Semaphore::new(1), sem1, sem2);
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(
            async move {
                wait_on_cond!(exec1, 1);
                // even if try to acquire 0, which always succeed,
                // we should fail if it is closed.
                let _g = sem1.acquire_permit(0).await.unwrap();
            },
            async move {
                sem2.close();
                update_cond!(exec2, 1);
            }
        );
    }

    #[test]
    #[should_panic]
    fn broken_semaphore_if_acquire_happens_first() {
        // Notice how in this test, for the acquire to happen first, we
        // need to block on the acquisition. So the semaphore starts at 0
        make_shared_var!(Semaphore::new(0), sem1, sem2);
        make_shared_var_mut!(0, exec1, exec2);

        test_executor!(
            async move {
                update_cond!(exec1, 1);
                let _g = sem1.acquire_permit(1).await.unwrap();
            },
            async move {
                wait_on_cond!(exec2, 1);
                sem2.close();
            }
        );
    }

    #[test]
    fn semaphore_overflow() {
        let ex = LocalExecutor::default();
        let semaphore = Rc::new(Semaphore::new(0));
        let semaphore_c = semaphore.clone();

        ex.run(async move {
            crate::spawn_local(async move {
                for _ in 0..100 {
                    Timer::new(Duration::from_micros(100)).await;
                }

                let waiters_count = semaphore_c.state.borrow().waiters.tags().count();

                assert_eq!(1, waiters_count);

                semaphore_c.signal(1);
            })
            .detach();

            semaphore.acquire(1).await.unwrap();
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

    fn was_woken(flag: &WakeFlag) -> bool {
        flag.0.load(Ordering::Relaxed)
    }

    type Acquiring = Pin<Box<dyn Future<Output = Result<()>>>>;

    thread_local! {
        static PARKED: std::cell::RefCell<Option<Acquiring>> =
            const { std::cell::RefCell::new(None) };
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

    /// Guards against a waker being dropped while the semaphore is borrowed:
    /// what its drop runs may need the semaphore, here to take another
    /// waiter out of the queue. That waiter used to be freed while linked.
    #[test]
    fn a_displaced_waker_is_dropped_with_the_semaphore_free() {
        let sem: &'static Semaphore = Box::leak(Box::new(Semaphore::new(0)));
        let mut first: Acquiring = Box::pin(sem.acquire(1));
        let mut second: Acquiring = Box::pin(sem.acquire(1));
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
        sem.signal(1);
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready());
    }

    #[test]
    fn a_signal_wakes_no_more_waiters_than_it_has_units_for() {
        let sem = Semaphore::new(0);
        let (first, first_waker) = flagged();
        let (second, second_waker) = flagged();
        let mut one = Box::pin(sem.acquire(1));
        let mut two = Box::pin(sem.acquire(1));
        assert!(one
            .as_mut()
            .poll(&mut Context::from_waker(&first_waker))
            .is_pending());
        assert!(two
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending());

        sem.signal(1);
        assert!(was_woken(&first));
        assert!(!was_woken(&second), "woken for a unit the first was given");
        drop(one);
        drop(two);
    }

    #[test]
    fn a_waiter_wanting_more_than_there_is_does_not_hold_up_a_smaller_one() {
        let sem = Semaphore::new(0);
        let (large, large_waker) = flagged();
        let (small, small_waker) = flagged();
        let mut three = Box::pin(sem.acquire(3));
        let mut one = Box::pin(sem.acquire(1));
        assert!(three
            .as_mut()
            .poll(&mut Context::from_waker(&large_waker))
            .is_pending());
        assert!(one
            .as_mut()
            .poll(&mut Context::from_waker(&small_waker))
            .is_pending());

        sem.signal(1);
        assert!(!was_woken(&large));
        assert!(was_woken(&small), "the smaller waiter was left waiting");
        drop(one);
        drop(three);
    }

    /// Guards against a woken waiter that cannot take its units going back
    /// to sleep with the wakeup, while a waiter it could have handed it to
    /// sleeps on.
    #[test]
    fn a_woken_waiter_that_sleeps_again_passes_the_wakeup_on() {
        let sem = Semaphore::new(0);
        let mut noop = Context::from_waker(Waker::noop());
        let mut one = Box::pin(sem.acquire(1));
        let mut two = Box::pin(sem.acquire(2));
        let mut third = Box::pin(sem.acquire(1));
        let (woken, waker) = flagged();
        assert!(one.as_mut().poll(&mut noop).is_pending());
        assert!(two.as_mut().poll(&mut noop).is_pending());
        assert!(third
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        sem.signal(1);
        sem.signal(1);
        assert!(one.as_mut().poll(&mut noop).is_ready());
        assert!(two.as_mut().poll(&mut noop).is_pending());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "a unit is free and the third waiter was never woken"
        );
    }

    struct Panics;

    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }

    /// Guards against a waker that panics leaving its waiter linked, so
    /// that dropping the waiter freed a node still in the list.
    #[test]
    fn a_panicking_waker_leaves_no_waiter_linked() {
        let sem = Semaphore::new(0);
        let mut waiter = Box::pin(sem.acquire(1));
        let waker = Waker::from(Arc::new(Panics));
        assert!(waiter
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        let signalled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sem.signal(1)));
        assert!(signalled.is_err());
        drop(waiter);
        assert!(
            sem.state.borrow().waiters.is_empty(),
            "a dropped waiter is still linked"
        );
    }

    /// Guards against a panicking waker stranding the remaining waiters
    /// already unlinked by `signal`.
    #[test]
    fn a_panicking_waker_still_wakes_remaining_signalled_waiters() {
        let sem = Semaphore::new(0);
        let mut first = Box::pin(sem.acquire(1));
        let mut second = Box::pin(sem.acquire(1));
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

        let signalled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sem.signal(2)));
        assert!(signalled.is_err());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the second waiter was stranded after the first waker panicked"
        );
        assert!(matches!(
            second.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(()))
        ));
        drop(first);
    }

    /// Guards against `close` stranding remaining waiters when an earlier
    /// waiter's waker panics.
    #[test]
    fn close_still_wakes_remaining_waiters_when_one_panics() {
        let sem = Semaphore::new(0);
        let mut first = Box::pin(sem.acquire(1));
        let mut second = Box::pin(sem.acquire(1));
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

        let closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sem.close()));
        assert!(closed.is_err());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the second waiter was never woken by close"
        );
        assert!(matches!(
            second.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Err(GlommioError::Closed(ResourceType::Semaphore { .. })))
        ));
        drop(first);
    }

    thread_local! {
        static WATCHED: RefCell<Option<Rc<Semaphore>>> = const { RefCell::new(None) };
    }

    struct LooksAtTheSemaphore;

    impl Wake for LooksAtTheSemaphore {
        fn wake(self: Arc<Self>) {
            WATCHED.with(|s| s.borrow().as_ref().unwrap().available());
        }
    }

    /// Guards against waking while the semaphore is still borrowed, which
    /// made a waker that looks at the semaphore panic.
    #[test]
    fn a_waker_can_look_at_the_semaphore() {
        let sem = Rc::new(Semaphore::new(0));
        WATCHED.with(|s| *s.borrow_mut() = Some(sem.clone()));
        let waker = Waker::from(Arc::new(LooksAtTheSemaphore));
        let mut cx = Context::from_waker(&waker);
        let mut signalled = Box::pin(sem.acquire(1));
        assert!(signalled.as_mut().poll(&mut cx).is_pending());
        sem.signal(1);
        assert!(signalled.as_mut().poll(&mut cx).is_ready());
        let mut closed = Box::pin(sem.acquire(1));
        assert!(closed.as_mut().poll(&mut cx).is_pending());
        sem.close();
        assert!(closed.as_mut().poll(&mut cx).is_ready());
        WATCHED.with(|s| s.borrow_mut().take());
    }

    #[test]
    fn dropping_a_woken_waiter_wakes_the_next() {
        let sem = Semaphore::new(0);
        let mut first = Box::pin(sem.acquire(1));
        let mut second = Box::pin(sem.acquire(1));
        let flag = Arc::new(WakeFlag::default());
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        let mut noop = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut noop).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());

        sem.signal(1);
        drop(first);

        assert!(
            flag.0.load(Ordering::Relaxed),
            "the second waiter was never woken"
        );
        assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }

    #[test]
    fn semaphore_ensure_execution_order() {
        let ex = LocalExecutor::default();
        let semaphore = Rc::new(Semaphore::new(0));

        let semaphore_c1 = semaphore.clone();
        let semaphore_c2 = semaphore.clone();
        let semaphore_c3 = semaphore.clone();

        let state = Rc::new(RefCell::new(0));

        let state_c1 = state.clone();
        let state_c2 = state.clone();
        let state_c3 = state.clone();

        ex.run(async move {
            let t1 = crate::spawn_local(async move {
                *state_c1.borrow_mut() = 1;
                let _g = semaphore_c1.acquire_permit(1).await.unwrap();
                assert_eq!(*state_c1.borrow(), 3);
                *state_c1.borrow_mut() = 4;
            });

            let t2 = crate::spawn_local(async move {
                while *state_c2.borrow() != 1 {
                    crate::executor().yield_task_queue_now().await;
                }

                *state_c2.borrow_mut() = 2;
                let _g = semaphore_c2.acquire_permit(1).await.unwrap();
                assert_eq!(*state_c2.borrow(), 4);
                *state_c2.borrow_mut() = 5;
            });

            let t3 = crate::spawn_local(async move {
                while *state_c3.borrow() != 2 {
                    crate::executor().yield_task_queue_now().await;
                }

                *state_c3.borrow_mut() = 3;
                let _g = semaphore_c3.acquire_permit(1).await.unwrap();
                assert_eq!(*state_c3.borrow(), 5);
            });

            crate::spawn_local(async move {
                while *state.borrow() != 3 {
                    crate::executor().yield_task_queue_now().await;
                }

                semaphore.signal(1);
            })
            .detach();

            or(or(t1, t2), t3).await;
        });
    }
}
