use std::future::Future;

use crate::{GlommioError, Task, TaskQueueHandle};

/// A visitor pass which could be acquired when entering a gate, and should be
/// released before the gate is closed.
#[derive(Debug)]
pub struct Pass {
    inner: glommio_core::sync::Pass,
}

impl Pass {
    /// A new pass is attempted to be retrieved from the same gate as this pass, honoring
    /// the request on the gate to close.
    ///
    /// # Errors
    ///
    /// If the gate was requested to close, this returns an error. If you want to
    /// clone unconditionally and forcefully delay closure, use [`Self::clone_ignoring_gate_closure`].
    pub fn try_clone(&self) -> Result<Self, GlommioError<()>> {
        self.inner
            .try_clone()
            .map(|inner| Self { inner })
            .map_err(GlommioError::from_gate)
    }

    /// Unlike [`Self::try_clone`], this will forcibly cause a new pass to be created
    /// even if a closure was requested. This isn't explicitly [Clone] to avoid accidentally
    /// cloning a pass without realizing that it prolongs the lifetime of the gate while
    /// ignoring any ongoing closure attempt. If you want to honor the gate closure,
    /// then use [`Self::try_clone`]. The resulting gate is then extended by the additional
    /// lifetime the cloned [Pass] is held for (if it's held for longer than all other
    /// passes already handed out).
    pub fn clone_ignoring_gate_closure(&self) -> Self {
        Self {
            inner: self.inner.clone_ignoring_gate_closure(),
        }
    }
}

/// Facility to achieve graceful shutdown by waiting for the dependent tasks
/// to complete.
#[derive(Clone, Debug)]
pub struct Gate {
    inner: glommio_core::sync::Gate,
}

impl Gate {
    /// Create a new [`Gate`](crate::sync::Gate)
    pub fn new() -> Self {
        Self {
            inner: glommio_core::sync::Gate::new(),
        }
    }

    /// Get a visitor pass which will be waited to be released on closing
    pub fn enter(&self) -> Result<Pass, GlommioError<()>> {
        self.inner
            .enter()
            .map(|inner| Pass { inner })
            .map_err(GlommioError::from_gate)
    }

    /// Spawn a task for which the gate will wait on closing into the current
    /// task queue.
    pub fn spawn<T: 'static>(
        &self,
        future: impl Future<Output = T> + 'static,
    ) -> Result<Task<T>, GlommioError<()>> {
        self.spawn_into(future, crate::executor().current_task_queue())
    }

    /// Spawn a task for which the gate will wait on closing
    pub fn spawn_into<T: 'static>(
        &self,
        future: impl Future<Output = T> + 'static,
        handle: TaskQueueHandle,
    ) -> Result<Task<T>, GlommioError<()>> {
        let pass = self.enter()?;
        crate::spawn_local_into(
            async move {
                let result = future.await;
                drop(pass);
                result
            },
            handle,
        )
    }

    /// Close the gate, and return a waiter for all spawned tasks to complete. If the gate is currently closing, the
    /// returned future will wait for it to close before returning a success. This is particularly useful if you might
    /// have a timeout on the close - the would otherwise be no safe way to retry & wait for remaining tasks to finish.
    ///
    /// NOTE: After this function returns, [is_open](Self::is_open) returns false and any subsequent attempts to acquire
    /// a pass will fail, even if you drop the future. The future will return an error if and only if the gate is
    /// already fully closed. The only way to acquire a new pass in this state is to call
    /// [Pass::clone_ignoring_gate_closure] on an existing [Pass] handle.
    pub fn close(&self) -> impl Future<Output = Result<(), GlommioError<()>>> {
        let fut = self.inner.close();
        async move { fut.await.map_err(GlommioError::from_gate) }
    }

    /// Whether the gate is open or not.
    pub fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    /// This returns true only if [Self::close] has been called and all spawned tasks are complete. If it returns false,
    /// you may call [Self::close] without it returning an error and it'll wait for all spawned tasks to complete.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// The number of passes currently held.
    #[cfg(test)]
    pub(crate) fn passes(&self) -> usize {
        self.inner.passes()
    }
}

impl Default for Gate {
    /// An open gate with no passes, the same as [`Gate::new`].
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{enclose, sync::Semaphore, timer::timeout, LocalExecutor, ResourceType};
    use futures::{join, FutureExt};
    use futures_lite::pin;
    use std::{
        cell::{Cell, RefCell},
        panic::{self, AssertUnwindSafe},
        rc::Rc,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::{Context, Poll, Wake, Waker},
        time::Duration,
    };

    #[test]
    fn a_default_gate_is_open_and_closes_like_a_new_one() {
        LocalExecutor::default().run(async {
            let gate = Gate::default();
            assert!(gate.is_open());
            assert!(!gate.is_closed());
            let pass = gate.enter().unwrap();
            let closing = gate.close();
            drop(pass);
            closing.await.unwrap();
            assert!(gate.is_closed());
        })
    }

    #[test]
    fn test_immediate_close() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            assert!(gate.is_open());

            gate.close().await.unwrap();
            assert!(!gate.is_open());

            assert!(gate.spawn(async {}).is_err());

            assert!(gate.close().await.is_err());
        })
    }

    #[test]
    fn test_future_close() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();

            let nr_tasks = 5;
            let running_tasks = Rc::new(Semaphore::new(0));
            let tasks_to_complete = Rc::new(Semaphore::new(0));

            let spawn_task = |i| {
                enclose!((running_tasks, tasks_to_complete) async move {
                    running_tasks.signal(1);
                    println!("[Task {i}] started, running tasks: {}", running_tasks.available());
                    tasks_to_complete.acquire(1).await.unwrap();
                    println!("[Task {i}] complete, tasks to complete: {}", tasks_to_complete.available());
                })
            };

            for i in 0..nr_tasks {
                gate.spawn(spawn_task(i)).unwrap().detach();
            }

            println!("Main: waiting for {nr_tasks} tasks");
            running_tasks.acquire(nr_tasks).await.unwrap();

            println!("Main: closing gate");
            let close_future =
                crate::spawn_local(enclose!((gate) async move { gate.close().await })).detach();
            crate::executor().yield_task_queue_now().await;
            assert!(!gate.is_open());
            assert!(gate.spawn(async {}).is_err());

            tasks_to_complete.signal(nr_tasks);
            close_future.await.unwrap().unwrap();
            println!("Main: gate is closed");
            assert_eq!(tasks_to_complete.available(), 0);
        })
    }

    #[test]
    fn test_dropped_task() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            let running = Rc::new(Cell::new(false));

            let task = gate
                .spawn(enclose!((running) async move {
                    running.set(true);
                }))
                .unwrap();

            drop(task);

            gate.close().await.unwrap();
            assert!(!running.get());
        })
    }

    #[test]
    fn test_concurrent_close() {
        LocalExecutor::default().run(async {
            let gate = &Gate::new();
            let gate_closures = &Semaphore::new(0);
            let closed = &RefCell::new(false);

            let pass = gate.enter().unwrap();

            join!(
                async {
                    gate_closures.signal(1);
                    gate.close().await.unwrap();
                    assert!(*closed.borrow());
                },
                async {
                    gate_closures.signal(1);
                    gate.close().await.unwrap();
                    assert!(*closed.borrow());
                },
                async {
                    gate_closures.acquire(2).await.unwrap();
                    drop(pass);
                    closed.replace(true);
                },
            );
        })
    }

    #[test]
    fn test_close_after_timed_out_close() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            let gate = &gate;
            let gate_closed_once = Rc::new(Semaphore::new(0));
            let task_gate = gate_closed_once.clone();

            let _task = gate
                .spawn(async move {
                    task_gate.acquire(1).await.unwrap();
                })
                .unwrap();

            timeout(Duration::from_millis(1), async move {
                gate.close().await.unwrap();
                Ok(())
            })
            .await
            .expect_err("Should have timed out");

            assert!(
                !gate.is_closed(),
                "Should still be waiting for a task that hasn't finished"
            );

            gate_closed_once.signal(1);

            gate.close().await.unwrap();
        })
    }

    #[test]
    fn test_marked_closed_without_waiting() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            // Even if task is immediately cancelled, the gate still closes.
            drop(gate.close());
            assert!(gate.is_closed());

            let gate = Gate::new();
            let pass = gate.enter().unwrap();
            // Even if task is cancelled, the gate is still marked as closing.
            drop(gate.close());
            assert!(!gate.is_open());
            assert!(!gate.is_closed());
            // Here we install a waiter after the aborted cancel.
            let wait_for_closure = gate.close();
            join!(
                async move {
                    drop(pass);
                },
                async move {
                    wait_for_closure.await.unwrap();
                }
            );
        })
    }

    #[test]
    fn test_closure_poll_order_irrelevant() {
        LocalExecutor::default().run(async {
            for poll_close1_first in [true, false] {
                let gate = Gate::new();
                let pass = gate.enter().unwrap();
                let close1 = gate.close();
                let close2 = gate.close();
                std::mem::drop(pass);
                let (close1, close2) = if poll_close1_first {
                    (close1, close2)
                } else {
                    (close2, close1)
                };
                close1
                    .now_or_never()
                    .expect("Close future should be ready")
                    .expect("Close signal should have arrived successfully");
                close2
                    .now_or_never()
                    .expect("Close future should be ready")
                    .expect("Close signal should have arrived successfully");
            }
        })
    }

    #[test]
    fn test_dropped_closure_still_unblocks() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            let pass = gate.enter().unwrap();
            let close1 = gate.close();
            let close2 = gate.close();
            std::mem::drop(close2);
            std::mem::drop(pass);
            close1.await.expect("Closure signal should still arrive");
        })
    }

    #[test]
    fn pass_is_cloneable_if_ignoring_pending_closure() {
        LocalExecutor::default().run(async {
            let gate = Gate::new();
            let pass1 = gate.enter().unwrap();
            let pass2 = pass1.try_clone().unwrap();
            assert_eq!(2, gate.passes());

            let closure = gate.close();
            pin!(closure);

            assert!(pass2.try_clone().is_err());
            assert_eq!(2, gate.passes());
            let pass3 = pass2.clone_ignoring_gate_closure();
            assert_eq!(3, gate.passes());
            drop(pass3);

            let dummy_waker = Waker::noop();
            let cx = &mut Context::from_waker(dummy_waker);
            assert!(closure.as_mut().poll(cx).is_pending());
            assert!(!gate.is_open());
            assert!(pass1.try_clone().is_err());
            assert!(pass2.try_clone().is_err());

            assert_eq!(2, gate.passes());

            drop(pass1);

            assert_eq!(1, gate.passes());
            assert!(!gate.is_closed());
            assert!(closure.as_mut().poll(cx).is_pending());

            drop(pass2);

            assert_eq!(0, gate.passes());
            assert!(gate.is_closed());
            assert!(closure.as_mut().poll(cx).is_ready());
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

    struct Panics;

    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("this waker panics");
        }
    }

    /// Guards against cancelled `close` futures leaving entries behind in the
    /// closing state across repeated retries.
    #[test]
    fn a_dropped_close_future_leaves_no_waiter_behind() {
        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let mut cx = Context::from_waker(Waker::noop());

        for _ in 0..16 {
            let mut closing = Box::pin(gate.close());
            assert!(closing.as_mut().poll(&mut cx).is_pending());
            drop(closing);
            assert!(!gate.is_open());
            assert!(!gate.is_closed());
        }

        let mut closing = Box::pin(gate.close());
        assert!(closing.as_mut().poll(&mut cx).is_pending());
        drop(pass);
        assert!(matches!(
            closing.as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
    }

    /// Guards against `notify_closed` holding a borrow on the gate state
    /// across `wake()`, which would break an inline waker that polls its
    /// closer or inspects the gate.
    #[test]
    fn a_closer_polled_inside_its_wake_sees_the_gate_closed() {
        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let closed = Rc::new(Cell::new(false));
        crate::test_utils::poll_on_wake(enclose! { (gate, closed) async move {
            gate.close().await.unwrap();
            assert!(gate.is_closed());
            assert!(matches!(
                gate.close().await,
                Err(GlommioError::Closed(ResourceType::Gate))
            ));
            closed.set(true);
        }});
        assert!(!closed.get());

        drop(pass);

        assert!(closed.get());
    }

    /// Guards against a panicking closer waker stranding the remaining
    /// closers when the last pass drops.
    #[test]
    fn a_panicking_waker_does_not_strand_other_closers() {
        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        let mut first = Box::pin(gate.close());
        let mut second = Box::pin(gate.close());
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

        let closed = panic::catch_unwind(AssertUnwindSafe(|| drop(pass)));
        assert!(closed.is_err());
        assert!(
            woken.0.load(Ordering::Relaxed),
            "the second closer was stranded after the first waker panicked"
        );
        assert!(matches!(
            second.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(()))
        ));
        drop(first);
    }

    thread_local! {
        static INSPECTED_GATE: RefCell<Option<Gate>> = const { RefCell::new(None) };
    }

    struct InspectsGateOnDrop;

    impl Wake for InspectsGateOnDrop {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for InspectsGateOnDrop {
        fn drop(&mut self) {
            INSPECTED_GATE.with(|slot| {
                if let Some(gate) = slot.borrow().as_ref() {
                    assert!(!gate.is_open());
                }
            });
        }
    }

    /// Guards against dropping a displaced waker while the gate state is still
    /// borrowed.
    #[test]
    fn replacing_a_closers_waker_drops_the_old_one_outside_the_borrow() {
        let gate = Gate::new();
        let pass = gate.enter().unwrap();
        INSPECTED_GATE.with(|slot| *slot.borrow_mut() = Some(gate.clone()));

        let mut closing = Box::pin(gate.close());
        {
            let first = Waker::from(Arc::new(InspectsGateOnDrop));
            assert!(closing
                .as_mut()
                .poll(&mut Context::from_waker(&first))
                .is_pending());
        }
        assert!(closing
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());

        drop(pass);
        assert!(matches!(
            closing
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
        INSPECTED_GATE.with(|slot| slot.borrow_mut().take());
    }
}
