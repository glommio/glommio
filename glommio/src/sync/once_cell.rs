//! A cell initialised at most once, possibly by an async initialiser.
//!
//! [`std::cell::OnceCell`] cannot help when the value must be produced by
//! something that awaits -- opening a file, resolving a name, asking a peer.
//! This one can, and it guarantees the initialiser runs once even when several
//! tasks reach the cell while initialisation is still in flight: the later
//! arrivals wait for the first rather than starting their own.
//!
//! # Examples
//!
//! ```
//! use glommio::{sync::OnceCell, LocalExecutor};
//!
//! let ex = LocalExecutor::default();
//! ex.run(async {
//!     let cell = OnceCell::new();
//!     let value = cell.get_or_init(|| async { 42 }).await;
//!     assert_eq!(*value, 42);
//! });
//! ```

#[doc(inline)]
pub use glommio_core::sync::OnceCell;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{timer::Timer, LocalExecutor};
    use std::{cell::RefCell, rc::Rc, time::Duration};

    #[test]
    fn an_empty_cell_has_nothing_in_it() {
        let cell: OnceCell<u32> = OnceCell::new();
        assert!(cell.get().is_none());
        assert!(!cell.is_initialized());
    }

    #[test]
    fn set_stores_a_value_once() {
        let cell = OnceCell::new();
        assert!(cell.set(1).is_ok());
        assert_eq!(cell.get(), Some(&1));
        assert!(cell.is_initialized());
        assert_eq!(
            cell.set(2),
            Err(2),
            "a second set should hand the value back"
        );
        assert_eq!(cell.get(), Some(&1), "the first value must survive");
    }

    #[test]
    fn get_or_init_runs_the_initialiser_once() {
        LocalExecutor::default().run(async {
            let cell = OnceCell::new();
            let runs = Rc::new(RefCell::new(0));

            for _ in 0..3 {
                let value = cell
                    .get_or_init(|| {
                        let runs = runs.clone();
                        async move {
                            *runs.borrow_mut() += 1;
                            41
                        }
                    })
                    .await;
                assert_eq!(*value, 41);
            }

            assert_eq!(*runs.borrow(), 1, "the initialiser ran more than once");
        });
    }

    #[test]
    fn get_or_try_init_stores_a_successful_value() {
        LocalExecutor::default().run(async {
            let cell = OnceCell::new();
            let value = cell
                .get_or_try_init(|| async { Ok::<_, String>(3) })
                .await
                .unwrap();
            assert_eq!(*value, 3);
            assert!(cell.is_initialized());
        });
    }

    #[test]
    fn a_failed_get_or_try_init_leaves_the_cell_empty() {
        LocalExecutor::default().run(async {
            let cell: OnceCell<u32> = OnceCell::new();
            let err = cell
                .get_or_try_init(|| async { Err::<u32, _>("catalog unreachable") })
                .await
                .unwrap_err();

            assert_eq!(err, "catalog unreachable");
            assert!(
                !cell.is_initialized(),
                "a failed initialiser must not poison the cell"
            );
            assert!(cell.get().is_none());
        });
    }

    #[test]
    fn a_cell_can_be_retried_after_a_failure() {
        LocalExecutor::default().run(async {
            let cell = OnceCell::new();
            let attempts = Rc::new(RefCell::new(0));

            for _ in 0..2 {
                let _ = cell
                    .get_or_try_init(|| {
                        let attempts = attempts.clone();
                        async move {
                            *attempts.borrow_mut() += 1;
                            Err::<u32, _>("still down")
                        }
                    })
                    .await;
            }

            let value = cell
                .get_or_try_init(|| async { Ok::<_, &str>(7) })
                .await
                .unwrap();

            assert_eq!(*value, 7);
            assert_eq!(*attempts.borrow(), 2, "each failure should have retried");
        });
    }

    #[test]
    #[allow(no_comments_allowed)]
    fn a_caller_waiting_behind_a_failed_init_runs_its_own() {
        LocalExecutor::default().run(async {
            let cell = Rc::new(OnceCell::new());
            let order = Rc::new(RefCell::new(Vec::new()));

            // The first initialiser suspends, then fails, so the second is
            // queued behind it and must not inherit the failure.
            let failing = crate::spawn_local({
                let cell = cell.clone();
                let order = order.clone();
                async move {
                    cell.get_or_try_init(|| {
                        let order = order.clone();
                        async move {
                            Timer::new(Duration::from_millis(20)).await;
                            order.borrow_mut().push("first failed");
                            Err::<u32, _>("no")
                        }
                    })
                    .await
                    .is_err()
                }
            })
            .detach();

            Timer::new(Duration::from_millis(5)).await;

            let second = cell
                .get_or_try_init(|| {
                    let order = order.clone();
                    async move {
                        order.borrow_mut().push("second ran");
                        Ok::<_, &str>(11)
                    }
                })
                .await;

            assert!(failing.await.unwrap());
            assert_eq!(*second.unwrap(), 11);
            assert_eq!(*order.borrow(), vec!["first failed", "second ran"]);
        });
    }

    #[test]
    #[allow(no_comments_allowed)]
    fn a_concurrent_get_or_init_waits_rather_than_initialising_again() {
        LocalExecutor::default().run(async {
            let cell = Rc::new(OnceCell::new());
            let runs = Rc::new(RefCell::new(0));

            // The first initialiser suspends, so the second arrives while
            // initialisation is still in flight.
            let slow = crate::spawn_local({
                let cell = cell.clone();
                let runs = runs.clone();
                async move {
                    *cell
                        .get_or_init(|| {
                            let runs = runs.clone();
                            async move {
                                Timer::new(Duration::from_millis(20)).await;
                                *runs.borrow_mut() += 1;
                                7
                            }
                        })
                        .await
                }
            })
            .detach();

            Timer::new(Duration::from_millis(5)).await;

            let second = *cell
                .get_or_init(|| {
                    let runs = runs.clone();
                    async move {
                        *runs.borrow_mut() += 1;
                        99
                    }
                })
                .await;

            assert_eq!(slow.await.unwrap(), 7);
            assert_eq!(second, 7, "the second caller should see the first value");
            assert_eq!(*runs.borrow(), 1, "the initialiser ran more than once");
        });
    }
}

#[cfg(test)]
mod write_once {
    use super::*;
    use crate::LocalExecutor;
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    /// A `set` that wins the race is what every later caller sees.
    ///
    /// The mirror of the test below: the permit makes the two orderings
    /// symmetrical, so whichever gets there first is the value, and the loser
    /// is told rather than silently discarded.
    #[test]
    fn an_initialiser_arriving_after_set_returns_the_value_that_is_there() {
        LocalExecutor::default().run(async {
            let cell: OnceCell<u32> = OnceCell::new();

            assert_eq!(cell.set(1), Ok(()));

            let mut ran = false;
            let value = cell
                .get_or_init(|| {
                    ran = true;
                    async { 2 }
                })
                .await;

            assert_eq!(*value, 1, "the value that was set stands");
            assert!(!ran, "and the initialiser was never run");
        });
    }

    /// `set` is refused while an initialiser holds the permit.
    ///
    /// It used to succeed, and the initialiser then threw its own value away
    /// when it woke: the caller of `get_or_init` waited for a computation
    /// whose result was discarded, which is a surprising thing to do quietly.
    /// `tokio::sync::OnceCell` reports this instead, and so does this now.
    ///
    /// The permit is also what makes the write safe. `get` hands out `&T`, so
    /// a second publication would have to either replace a value a reader
    /// already holds a reference to, or be dropped; holding the permit across
    /// the await means neither can arise.
    #[test]
    #[allow(no_comments_allowed)]
    fn set_is_refused_while_an_initialiser_holds_the_permit() {
        LocalExecutor::default().run(async {
            let cell: Rc<OnceCell<u32>> = Rc::new(OnceCell::new());
            let entered = Rc::new(Cell::new(false));
            let (release, released) = futures::channel::oneshot::channel::<()>();

            let initialiser = crate::spawn_local({
                let cell = cell.clone();
                let entered = entered.clone();
                async move {
                    *cell
                        .get_or_init(|| async move {
                            entered.set(true);
                            released.await.unwrap();
                            2
                        })
                        .await
                }
            });

            let deadline = Instant::now() + Duration::from_secs(10);
            while !entered.get() {
                assert!(
                    Instant::now() < deadline,
                    "the initialiser never entered `init`"
                );
                crate::executor().yield_now().await;
            }

            assert_eq!(
                cell.set(1),
                Err(1),
                "an initialiser is mid-flight, so the value is not ours to set"
            );
            assert_eq!(cell.get(), None, "and nothing was published");

            release.send(()).unwrap();
            assert_eq!(initialiser.await, 2, "the initialiser's own value stands");
            assert_eq!(cell.get(), Some(&2));

            assert_eq!(
                cell.set(3),
                Err(3),
                "and a set after the fact is refused as well"
            );
        });
    }

    #[test]
    fn an_initialiser_still_wins_when_nothing_races_it() {
        LocalExecutor::default().run(async {
            let cell: OnceCell<u32> = OnceCell::new();
            assert_eq!(*cell.get_or_init(|| async { 7 }).await, 7);
            assert_eq!(cell.set(9), Err(9), "already initialised");
            assert_eq!(cell.get(), Some(&7));
        });
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::LocalExecutor;
    use std::cell::Cell;

    #[test]
    fn get_mut_reaches_the_value() {
        let mut cell = OnceCell::new();
        assert!(cell.get_mut().is_none(), "empty cell has nothing to borrow");
        cell.set(1u32).unwrap();
        *cell.get_mut().unwrap() += 1;
        assert_eq!(cell.get(), Some(&2));
    }

    /// `take` is the one method that removes a value, which is what the safety
    /// argument in `get` now has to account for. It is sound because `&mut
    /// self` excludes any live shared reference.
    #[test]
    fn take_empties_the_cell_and_leaves_it_reusable() {
        LocalExecutor::default().run(async {
            let mut cell = OnceCell::new();
            cell.set(1u32).unwrap();

            assert_eq!(cell.take(), Some(1));
            assert_eq!(cell.take(), None, "taking twice yields nothing");
            assert!(!cell.is_initialized());

            assert_eq!(
                *cell.get_or_init(|| async { 2 }).await,
                2,
                "an emptied cell initialises again"
            );
        });
    }

    #[test]
    fn into_inner_yields_the_value() {
        let cell = OnceCell::new();
        cell.set(9u32).unwrap();
        assert_eq!(cell.into_inner(), Some(9));
        assert_eq!(OnceCell::<u32>::new().into_inner(), None);
    }

    #[test]
    fn from_starts_initialised() {
        let cell = OnceCell::from(4u32);
        assert!(cell.is_initialized());
        assert_eq!(cell.get(), Some(&4));
        assert_eq!(
            cell.set(5),
            Err(5),
            "an initialised cell refuses a second value"
        );
    }

    /// Taking the value while an initialiser is suspended is impossible by
    /// construction: `get_or_init` borrows the cell shared, so no `&mut self`
    /// can exist at the same time. This records that the emptied cell's
    /// machinery is left in a usable state rather than a half-held one.
    #[test]
    fn a_taken_cell_still_serialises_its_initialisers() {
        LocalExecutor::default().run(async {
            let mut cell = OnceCell::new();
            cell.set(1u32).unwrap();
            cell.take();

            let runs = std::rc::Rc::new(Cell::new(0));
            for _ in 0..3 {
                let r = runs.clone();
                cell.get_or_init(|| async move {
                    r.set(r.get() + 1);
                    7u32
                })
                .await;
            }
            assert_eq!(runs.get(), 1, "the initialiser still runs exactly once");
            assert_eq!(cell.get(), Some(&7));
        });
    }
}

#[cfg(test)]
mod std_trait_tests {
    use super::*;
    use crate::LocalExecutor;
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    #[test]
    fn debug_shows_the_value() {
        assert_eq!(format!("{:?}", OnceCell::from(42u32)), "OnceCell(42)");
        assert_eq!(
            format!("{:?}", OnceCell::<u32>::new()),
            "OnceCell(<uninit>)"
        );

        let std_cell = std::cell::OnceCell::from(42u32);
        assert_eq!(
            format!("{:?}", OnceCell::from(42u32)),
            format!("{std_cell:?}"),
            "the full case matches std"
        );
    }

    #[test]
    fn clone_copies_a_published_value() {
        let cell = OnceCell::from(String::from("hello"));
        let copy = cell.clone();
        assert_eq!(copy.get().map(String::as_str), Some("hello"));
        assert_eq!(
            OnceCell::<String>::new().clone().get(),
            None,
            "an empty cell clones empty"
        );
    }

    /// `Clone` takes `&self`, so it can run while an initialiser is suspended.
    /// The value is not published yet, so the clone is empty and initialises
    /// itself independently rather than blocking on the original's semaphore.
    #[test]
    #[allow(no_comments_allowed)]
    fn a_clone_taken_mid_initialisation_is_empty_and_independent() {
        LocalExecutor::default().run(async {
            let cell: Rc<OnceCell<u32>> = Rc::new(OnceCell::new());
            let entered = Rc::new(Cell::new(false));
            let (release, released) = futures::channel::oneshot::channel::<()>();

            let initialising = crate::spawn_local({
                let cell = cell.clone();
                let entered = entered.clone();
                async move {
                    *cell
                        .get_or_init(|| async move {
                            entered.set(true);
                            released.await.unwrap();
                            1u32
                        })
                        .await
                }
            });

            let cloner = crate::spawn_local({
                let cell = cell.clone();
                async move {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !entered.get() {
                        assert!(
                            Instant::now() < deadline,
                            "the initialiser never entered `init`"
                        );
                        crate::executor().yield_now().await;
                    }
                    // Explicit: `cell.clone()` would clone the `Rc`, not the cell.
                    let copy = OnceCell::clone(&cell);
                    assert_eq!(
                        copy.get(),
                        None,
                        "nothing published yet, so the clone is empty"
                    );
                    release.send(()).unwrap();
                    // Its own semaphore, so this does not queue behind the original.
                    *copy.get_or_init(|| async { 2u32 }).await
                }
            });

            assert_eq!(initialising.await, 1);
            assert_eq!(cloner.await, 2, "the clone initialised itself");
            assert_eq!(cell.get(), Some(&1), "the original is unaffected");
        });
    }

    #[test]
    fn eq_compares_values_not_identity() {
        assert_eq!(OnceCell::from(1u32), OnceCell::from(1u32));
        assert_ne!(OnceCell::from(1u32), OnceCell::from(2u32));
        assert_eq!(OnceCell::<u32>::new(), OnceCell::<u32>::new());
        assert_ne!(OnceCell::from(1u32), OnceCell::<u32>::new());
    }
}

#[cfg(test)]
mod reentrancy_tests {
    use super::*;
    use crate::{timer::sleep, LocalExecutor};
    use std::{
        cell::{Cell, RefCell},
        future::{poll_fn, Future},
        pin::Pin,
        rc::Rc,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    /// Re-entering from the initialiser's own call stack is the case that can
    /// never make progress, so it panics rather than waiting for itself.
    #[test]
    #[should_panic(expected = "re-entered its own cell")]
    #[allow(no_comments_allowed)]
    fn a_reentrant_initialiser_panics() {
        LocalExecutor::default().run(async {
            let cell: Rc<OnceCell<u32>> = Rc::new(OnceCell::new());
            let inner = cell.clone();
            cell.get_or_init(|| async move {
                // Would queue behind the permit this very call already holds.
                *inner.get_or_init(|| async { 1 }).await
            })
            .await;
        });
    }

    /// The case the type exists for: a second task arrives while the
    /// initialiser is suspended. It must wait, not panic, and the initialiser
    /// must still run exactly once.
    #[test]
    #[allow(no_comments_allowed)]
    fn a_second_task_waits_rather_than_panicking() {
        LocalExecutor::default().run(async {
            let cell: Rc<OnceCell<u32>> = Rc::new(OnceCell::new());
            let runs = Rc::new(Cell::new(0));

            let first = crate::spawn_local({
                let (cell, runs) = (cell.clone(), runs.clone());
                async move {
                    *cell
                        .get_or_init(|| async {
                            runs.set(runs.get() + 1);
                            // Suspends inside the initialiser, which is when
                            // the other task reaches the cell.
                            sleep(Duration::from_millis(20)).await;
                            7u32
                        })
                        .await
                }
            });

            let second = crate::spawn_local({
                let (cell, runs) = (cell.clone(), runs.clone());
                async move {
                    sleep(Duration::from_millis(5)).await;
                    *cell
                        .get_or_init(|| async {
                            runs.set(runs.get() + 1);
                            99u32
                        })
                        .await
                }
            });

            assert_eq!(first.await, 7, "the first task's value wins");
            assert_eq!(second.await, 7, "the second task sees the same value");
            assert_eq!(runs.get(), 1, "the initialiser ran exactly once");
        });
    }

    /// A panicking initialiser must lower the flag on its way out, or the cell
    /// would refuse every later caller.
    #[test]
    fn a_panicking_initialiser_leaves_the_cell_usable() {
        LocalExecutor::default().run(async {
            let cell: OnceCell<u32> = OnceCell::new();

            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                futures_lite::future::block_on(
                    cell.get_or_init(|| async { panic!("initialiser gave up") }),
                );
            }));
            assert!(panicked.is_err(), "the initialiser's panic propagated");

            assert_eq!(*cell.get_or_init(|| async { 5 }).await, 5);
        });
    }

    /// The fallible path takes the same guard.
    #[test]
    #[should_panic(expected = "re-entered its own cell")]
    fn a_reentrant_try_initialiser_panics() {
        LocalExecutor::default().run(async {
            let cell: Rc<OnceCell<u32>> = Rc::new(OnceCell::new());
            let inner = cell.clone();
            let _ = cell
                .get_or_try_init(|| async move {
                    inner
                        .get_or_try_init(|| async { Ok::<_, ()>(1) })
                        .await
                        .copied()
                })
                .await;
        });
    }

    /// The flag has to be raised across the call to `init`, not only across
    /// the future it returns: a closure can re-enter synchronously, before
    /// there is anything to poll.
    #[test]
    #[should_panic(expected = "re-entered its own cell")]
    fn an_initialiser_that_reenters_before_returning_a_future_panics() {
        let cell = OnceCell::<u32>::new();
        let mut outer = Box::pin(cell.get_or_try_init(|| {
            let mut inner = Box::pin(cell.get_or_init(|| async { 1 }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(inner.as_mut().poll(&mut cx).is_pending());
            async move { Ok::<_, ()>(*inner.await) }
        }));

        let mut cx = Context::from_waker(Waker::noop());
        assert!(outer.as_mut().poll(&mut cx).is_pending());
        assert!(cell.get().is_none());
    }

    /// Checking once on entry is not enough. This waiter is created and polled
    /// while the flag is still clear, and only then handed to the initialiser
    /// to await, so the check has to run on every poll.
    #[test]
    #[should_panic(expected = "re-entered its own cell")]
    fn a_waiter_polled_before_entry_panics_when_awaited_inside_it() {
        type Waiting<'a> = Pin<Box<dyn Future<Output = &'a u32> + 'a>>;

        let cell = OnceCell::<u32>::new();
        let slot: RefCell<Option<Waiting<'_>>> = RefCell::new(None);
        let mut outer = Box::pin(cell.get_or_init(|| async {
            let inner = poll_fn(|_| match slot.borrow_mut().take() {
                Some(inner) => Poll::Ready(inner),
                None => Poll::Pending,
            })
            .await;
            *inner.await
        }));

        let mut cx = Context::from_waker(Waker::noop());
        assert!(outer.as_mut().poll(&mut cx).is_pending());

        let mut inner: Waiting<'_> = Box::pin(cell.get_or_init(|| async { 2 }));
        assert!(inner.as_mut().poll(&mut cx).is_pending());
        *slot.borrow_mut() = Some(inner);

        assert!(outer.as_mut().poll(&mut cx).is_pending());
        assert!(cell.get().is_none());
    }
}
