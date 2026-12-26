//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! Model checks of the foreign wake protocol, run under loom:
//!
//! ```bash
//! RUSTFLAGS="--cfg loom" cargo test --release -p glommio --lib loom_tests
//! ```
//!
//! An eventfd write is a counter here, and "sleeping" records that the owner
//! decided to sleep. The properties are checked after every thread has joined.

use super::new_sleep_notifier;
use loom::{
    sync::atomic::{AtomicBool as LoomBool, AtomicUsize as LoomUsize},
    thread,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Wake, Waker},
};

#[derive(Default)]
struct Counts {
    woken: AtomicUsize,
    dropped: AtomicUsize,
}

struct Counted(Arc<Counts>);

impl Wake for Counted {
    fn wake(self: Arc<Self>) {
        self.0.woken.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

fn waker() -> (Waker, Arc<Counts>) {
    let counts = Arc::new(Counts::default());
    (Waker::from(Arc::new(Counted(counts.clone()))), counts)
}

/// P1: an owner that sleeps does so with every waker either woken or an
/// eventfd write pending, so a real owner would wake and drain it.
///
/// Sleeping is modelled as waiting for the producer to finish: a real owner
/// stays asleep until something wakes it, so nothing it does on waking can
/// affect what the producer saw.
#[test]
fn no_wake_is_lost_when_the_owner_sleeps() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let (w, counts) = waker();

        let mut producer = Some({
            let notifier = notifier.clone();
            thread::spawn(move || notifier.queue_waker(w, false))
        });

        notifier
            .sleep_unless_woken(
                || notifier.process_foreign_wakes(),
                || {
                    producer.take().unwrap().join().unwrap();
                    assert!(
                        counts.woken.load(Ordering::SeqCst) == 1 || notifier.signals() > 0,
                        "the owner slept with a waker queued and nothing to wake it"
                    );
                    Ok(())
                },
            )
            .unwrap();
        if let Some(producer) = producer {
            producer.join().unwrap();
        }
    });
}

/// P2: a forced wake reaches a busy owner, whatever an ordinary wake did first.
#[test]
fn a_forced_wake_gets_through_to_a_busy_owner() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let (ordinary, _) = waker();
        let (forced, forced_counts) = waker();

        let producer = {
            let notifier = notifier.clone();
            thread::spawn(move || {
                notifier.queue_waker(ordinary, false);
                notifier.queue_waker(forced, true);
            })
        };

        notifier.process_foreign_wakes();
        producer.join().unwrap();

        assert!(
            forced_counts.woken.load(Ordering::SeqCst) == 1 || notifier.signals() > 0,
            "a forced wake was neither delivered nor signalled"
        );
    });
}

/// P3: once closed, nothing is left queued and every waker was woken or
/// dropped, exactly once.
#[test]
fn closing_leaves_nothing_behind() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let (w, counts) = waker();

        let producer = {
            let notifier = notifier.clone();
            thread::spawn(move || notifier.queue_waker(w, false))
        };

        notifier.close_foreign_wakes();
        producer.join().unwrap();

        assert_eq!(
            notifier.process_foreign_wakes(),
            0,
            "a waker outlived close"
        );
        assert_eq!(counts.dropped.load(Ordering::SeqCst), 1);
        assert!(counts.woken.load(Ordering::SeqCst) <= 1);
    });
}

/// P4: a producer that publishes outside the waker queue and then notifies,
/// as a shared channel does, cannot be missed by an owner going to sleep.
///
/// The channel's push is a store-release with nothing after it but the
/// notify. Unlike `queue_waker`, nothing in between orders that store
/// before the notify's look at `should_notify`.
#[test]
fn a_notify_after_a_plain_publish_is_not_lost() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let published = Arc::new(super::sync::AtomicBool::new(false));

        let mut producer = Some({
            let notifier = notifier.clone();
            let published = published.clone();
            thread::spawn(move || {
                published.store(true, Ordering::Release);
                notifier.notify(false);
            })
        });

        notifier
            .sleep_unless_woken(
                || published.load(Ordering::Acquire) as usize,
                || {
                    producer.take().unwrap().join().unwrap();
                    assert!(
                        notifier.signals() > 0,
                        "the owner slept over a published value with nothing to wake it"
                    );
                    Ok(())
                },
            )
            .unwrap();
        if let Some(producer) = producer {
            producer.join().unwrap();
        }
    });
}

/// P5: an owner that comes back awake, whether it found a waker or slept,
/// has notification off, so an ordinary wake after that writes nothing.
#[test]
fn an_awake_owner_is_not_signalled_by_an_ordinary_wake() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let (w, _) = waker();

        let mut producer = Some({
            let notifier = notifier.clone();
            thread::spawn(move || notifier.queue_waker(w, false))
        });

        notifier
            .sleep_unless_woken(
                || notifier.process_foreign_wakes(),
                || {
                    producer.take().unwrap().join().unwrap();
                    Ok(())
                },
            )
            .unwrap();
        if let Some(producer) = producer {
            producer.join().unwrap();
        }

        let before = notifier.signals();
        notifier.notify(false);
        assert_eq!(
            notifier.signals(),
            before,
            "an ordinary wake signalled an owner that was awake"
        );
    });
}

/// One half of a shared channel connecting, as `connect()` does: publish
/// its executor's id, then look for the peer's. A half that finds its peer
/// notifies the peer's executor; one that does not parks until it does.
///
/// Parking waits for the peer to finish, then checks it was signalled: a
/// real executor stays asleep until something writes its eventfd.
fn connect_half(
    me: usize,
    ids: &[LoomUsize; 2],
    notifiers: &[Arc<super::SleepNotifier>; 2],
    parked: &[LoomBool; 2],
    done: &[LoomBool; 2],
) {
    let peer = 1 - me;
    let peer_connected = || ids[peer].load(Ordering::Acquire) != 0;
    ids[me].store(notifiers[me].id(), Ordering::Release);
    let found = peer_connected()
        || notifiers[me]
            .sleep_unless_woken(
                || peer_connected() as usize,
                || {
                    parked[me].store(true, Ordering::SeqCst);
                    while !done[peer].load(Ordering::SeqCst) {
                        assert!(
                            !parked[peer].load(Ordering::SeqCst),
                            "both halves parked, each waiting for the other"
                        );
                        thread::yield_now();
                    }
                    assert!(
                        notifiers[me].signals() > 0,
                        "a half parked with its peer connected and nothing to wake it"
                    );
                    Ok(())
                },
            )
            .unwrap()
            > 0;
    if found {
        notifiers[peer].notify(false);
    }
    done[me].store(true, Ordering::SeqCst);
}

/// P6: two halves of a shared channel connecting at once never leave one
/// of them parked with nothing to wake it.
#[test]
fn a_connect_is_not_left_waiting_for_a_peer_that_connected() {
    loom::model(|| {
        let notifiers = Arc::new([new_sleep_notifier().unwrap(), new_sleep_notifier().unwrap()]);
        let ids = Arc::new([LoomUsize::new(0), LoomUsize::new(0)]);
        let parked = Arc::new([LoomBool::new(false), LoomBool::new(false)]);
        let done = Arc::new([LoomBool::new(false), LoomBool::new(false)]);

        let other = {
            let (notifiers, ids, parked, done) =
                (notifiers.clone(), ids.clone(), parked.clone(), done.clone());
            thread::spawn(move || connect_half(1, &ids, &notifiers, &parked, &done))
        };
        connect_half(0, &ids, &notifiers, &parked, &done);
        other.join().unwrap();
    });
}

/// P7: a half dropped without connecting, racing its peer's `connect()`,
/// never leaves that connect parked with nothing to wake it.
///
/// The drop marks itself disconnected, then looks for the peer's id and
/// notifies the peer's executor only if it is set. The `SeqCst` fence
/// between the two pairs with the `SeqCst` fence the connecting side parks
/// behind: either the park drain sees the disconnect, or the drop sees the
/// connecting side's id and notifies it.
#[test]
fn a_connect_is_not_left_waiting_for_a_peer_dropped_unconnected() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let ids = Arc::new([LoomUsize::new(0), LoomUsize::new(0)]);

        let mut dropper = Some({
            let (notifier, ids) = (notifier.clone(), ids.clone());
            thread::spawn(move || {
                ids[1].swap(usize::MAX, Ordering::Release);
                super::sync::fence(Ordering::SeqCst);
                if ids[0].load(Ordering::Acquire) != 0 {
                    notifier.notify(false);
                }
            })
        });

        let peer_gone = || ids[1].load(Ordering::Acquire) != 0;
        ids[0].store(notifier.id(), Ordering::Release);
        if !peer_gone() {
            notifier
                .sleep_unless_woken(
                    || peer_gone() as usize,
                    || {
                        dropper.take().unwrap().join().unwrap();
                        assert!(
                            notifier.signals() > 0,
                            "a connect parked with its peer dropped and nothing to wake it"
                        );
                        Ok(())
                    },
                )
                .unwrap();
        }
        if let Some(dropper) = dropper {
            dropper.join().unwrap();
        }
    });
}

/// P8: two concurrent producers racing a single sleeper via `notify(false)`
/// never lose a wakeup when `notify` checks `should_notify.load(Relaxed)`
/// before attempting `compare_exchange(true, false)`.
///
/// Whichever producer wins the CAS signals the eventfd; the loser's skipped
/// signal is safe because the winner's signal wakes the sleeper, which then
/// drains both published slots.
#[test]
fn two_concurrent_producers_never_lose_a_wake_with_load_then_cas() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let pub1 = Arc::new(super::sync::AtomicBool::new(false));
        let pub2 = Arc::new(super::sync::AtomicBool::new(false));

        let mut p1 = Some({
            let (notifier, pub1) = (notifier.clone(), pub1.clone());
            thread::spawn(move || {
                pub1.store(true, Ordering::Release);
                notifier.notify(false);
            })
        });
        let mut p2 = Some({
            let (notifier, pub2) = (notifier.clone(), pub2.clone());
            thread::spawn(move || {
                pub2.store(true, Ordering::Release);
                notifier.notify(false);
            })
        });

        notifier
            .sleep_unless_woken(
                || {
                    (pub1.load(Ordering::Acquire) as usize)
                        + (pub2.load(Ordering::Acquire) as usize)
                },
                || {
                    p1.take().unwrap().join().unwrap();
                    p2.take().unwrap().join().unwrap();
                    assert!(
                        notifier.signals() > 0,
                        "the owner slept over two published values with nothing to wake it"
                    );
                    Ok(())
                },
            )
            .unwrap();
        if let Some(p1) = p1 {
            p1.join().unwrap();
        }
        if let Some(p2) = p2 {
            p2.join().unwrap();
        }
    });
}

/// P9: two consecutive `sleep_unless_woken` rounds racing two producers
/// exhaustively verify the Sleep 1 -> Sleep 2 CAS ABA interleaving.
///
/// If Producer 1 loads `should_notify == true` during Sleep 1, stalls before
/// its CAS, and then clears Sleep 2's `true` with `CAS(true -> false)`,
/// Producer 2 may observe `false` and skip signaling, yet Producer 1 itself
/// won the CAS after Sleep 2 prepared to sleep (after `consumed` snapshotted
/// prior eventfd drains) and therefore signals Sleep 2.
#[test]
fn consecutive_sleeps_survive_producer_cas_aba_interleaving() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let pub1 = Arc::new(super::sync::AtomicBool::new(false));
        let pub2 = Arc::new(super::sync::AtomicBool::new(false));

        let mut p1 = Some({
            let (notifier, pub1) = (notifier.clone(), pub1.clone());
            thread::spawn(move || {
                pub1.store(true, Ordering::Release);
                notifier.notify(false);
            })
        });
        let mut p2 = Some({
            let (notifier, pub2) = (notifier.clone(), pub2.clone());
            thread::spawn(move || {
                pub2.store(true, Ordering::Release);
                notifier.notify(false);
            })
        });

        let _ = notifier
            .sleep_unless_woken(|| pub1.load(Ordering::Acquire) as usize, || Ok(()))
            .unwrap();

        let consumed_before_sleep2 = notifier.signals();
        notifier
            .sleep_unless_woken(
                || pub2.load(Ordering::Acquire) as usize,
                || {
                    p1.take().unwrap().join().unwrap();
                    p2.take().unwrap().join().unwrap();
                    assert!(
                        notifier.signals() > consumed_before_sleep2,
                        "sleep 2 parked over pub2 with no fresh signal after round 1 ABA"
                    );
                    Ok(())
                },
            )
            .unwrap();

        if let Some(p1) = p1 {
            p1.join().unwrap();
        }
        if let Some(p2) = p2 {
            p2.join().unwrap();
        }
    });
}

/// P10: two concurrent foreign-wake producers racing an awake drain
/// (`has_foreign_wakes.swap(false, SeqCst)`) followed by `sleep_unless_woken`
/// never strand either waker behind a cleared fast-path flag.
///
/// Coverage note: shipping `SleepNotifier` uses `crossbeam::channel`, whose
/// internal atomics are uninstrumented by Loom. `queue_waker_with` inserts a
/// `#[cfg(loom)] loom::thread::yield_now()` after `waker_sender.send(...)` so
/// Loom explores preemption between the channel send and
/// `has_foreign_wakes.swap(true, SeqCst)`. Full C++20/RC11 release-sequence
/// weak-memory ordering for this exact flag protocol is verified with Loom
/// atomics in P11 and P12 below.
#[test]
fn two_producers_foreign_wakes_fast_path_never_loses_a_wake() {
    loom::model(|| {
        let notifier = new_sleep_notifier().unwrap();
        let (w1, c1) = waker();
        let (w2, c2) = waker();

        let mut p1 = Some({
            let notifier = notifier.clone();
            thread::spawn(move || notifier.queue_waker(w1, false))
        });
        let mut p2 = Some({
            let notifier = notifier.clone();
            thread::spawn(move || notifier.queue_waker(w2, false))
        });

        let _ = notifier.process_foreign_wakes();

        let signals_before_sleep = notifier.signals();
        notifier
            .sleep_unless_woken(
                || notifier.process_foreign_wakes(),
                || {
                    p1.take().unwrap().join().unwrap();
                    p2.take().unwrap().join().unwrap();
                    let both_woken = c1.woken.load(Ordering::SeqCst) == 1
                        && c2.woken.load(Ordering::SeqCst) == 1;
                    assert!(
                        both_woken || notifier.signals() > signals_before_sleep,
                        "owner slept with an undelivered foreign waker and no fresh signal"
                    );
                    Ok(())
                },
            )
            .unwrap();

        if let Some(p1) = p1 {
            p1.join().unwrap();
        }
        if let Some(p2) = p2 {
            p2.join().unwrap();
        }
        let _ = notifier.process_foreign_wakes();
        assert_eq!(c1.woken.load(Ordering::SeqCst), 1);
        assert_eq!(c2.woken.load(Ordering::SeqCst), 1);
    });
}

/// P11: models `BlockingThreadPool`'s lock-free `has_responses` fast path with
/// two concurrent workers and a spuriously pre-set `has_responses == true`
/// racing an awake `flush()` (`swap(false, SeqCst)`) followed by
/// `sleep_unless_woken`.
///
/// Uses raw Loom atomics for both response slots (with no hidden mutex
/// between workers) so Loom checks (with `preemption_bound = Some(3)`) the
/// C++20/RC11 memory order between `resp.store(Release)`,
/// `has_responses.swap(true, SeqCst)` (RMW preserving the release sequence
/// across concurrent workers), `has_responses.swap(false, SeqCst)`, and
/// `SleepNotifier`'s Dekker fences.
#[test]
fn blocking_pool_two_workers_has_responses_dekker_never_loses_a_wake() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let notifier = new_sleep_notifier().unwrap();
        let has_responses = Arc::new(LoomBool::new(true));
        let resp1 = Arc::new(LoomBool::new(false));
        let resp2 = Arc::new(LoomBool::new(false));
        let drained1 = std::cell::Cell::new(false);
        let drained2 = std::cell::Cell::new(false);

        let mut w1 = Some({
            let (notifier, has_responses, resp1) =
                (notifier.clone(), has_responses.clone(), resp1.clone());
            thread::spawn(move || {
                resp1.store(true, Ordering::Release);
                has_responses.swap(true, Ordering::SeqCst);
                notifier.notify(false);
            })
        });
        let mut w2 = Some({
            let (notifier, has_responses, resp2) =
                (notifier.clone(), has_responses.clone(), resp2.clone());
            thread::spawn(move || {
                resp2.store(true, Ordering::Release);
                has_responses.swap(true, Ordering::SeqCst);
                notifier.notify(false);
            })
        });

        let flush = || -> usize {
            if !has_responses.load(Ordering::Acquire) {
                return 0;
            }
            has_responses.swap(false, Ordering::SeqCst);
            let mut woke = 0;
            if !drained1.get() && resp1.load(Ordering::Acquire) {
                drained1.set(true);
                woke += 1;
            }
            if !drained2.get() && resp2.load(Ordering::Acquire) {
                drained2.set(true);
                woke += 1;
            }
            woke
        };

        let _ = flush();

        let signals_before_sleep = notifier.signals();
        notifier
            .sleep_unless_woken(flush, || {
                w1.take().unwrap().join().unwrap();
                w2.take().unwrap().join().unwrap();
                let both_drained = drained1.get() && drained2.get();
                assert!(
                    both_drained || notifier.signals() > signals_before_sleep,
                    "owner slept with an undrained blocking response and no fresh signal"
                );
                Ok(())
            })
            .unwrap();

        if let Some(w1) = w1 {
            w1.join().unwrap();
        }
        if let Some(w2) = w2 {
            w2.join().unwrap();
        }
        let _ = flush();
        assert!(drained1.get() && drained2.get());
    });
}

/// P12: two consecutive `sleep_unless_woken` rounds racing two lock-free
/// `has_responses` producers verify there is no lost-wake ABA across rounds.
#[test]
fn blocking_pool_consecutive_sleeps_with_has_responses_flag() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let notifier = new_sleep_notifier().unwrap();
        let has_responses = Arc::new(LoomBool::new(false));
        let resp1 = Arc::new(LoomBool::new(false));
        let resp2 = Arc::new(LoomBool::new(false));
        let drained1 = std::cell::Cell::new(false);
        let drained2 = std::cell::Cell::new(false);

        let mut w1 = Some({
            let (notifier, has_responses, resp1) =
                (notifier.clone(), has_responses.clone(), resp1.clone());
            thread::spawn(move || {
                resp1.store(true, Ordering::Release);
                has_responses.swap(true, Ordering::SeqCst);
                notifier.notify(false);
            })
        });
        let mut w2 = Some({
            let (notifier, has_responses, resp2) =
                (notifier.clone(), has_responses.clone(), resp2.clone());
            thread::spawn(move || {
                resp2.store(true, Ordering::Release);
                has_responses.swap(true, Ordering::SeqCst);
                notifier.notify(false);
            })
        });

        let flush = || -> usize {
            if !has_responses.load(Ordering::Acquire) {
                return 0;
            }
            has_responses.swap(false, Ordering::SeqCst);
            let mut woke = 0;
            if !drained1.get() && resp1.load(Ordering::Acquire) {
                drained1.set(true);
                woke += 1;
            }
            if !drained2.get() && resp2.load(Ordering::Acquire) {
                drained2.set(true);
                woke += 1;
            }
            woke
        };

        let _ = notifier.sleep_unless_woken(&flush, || Ok(())).unwrap();

        let signals_before_sleep2 = notifier.signals();
        notifier
            .sleep_unless_woken(&flush, || {
                w1.take().unwrap().join().unwrap();
                w2.take().unwrap().join().unwrap();
                let both_drained = drained1.get() && drained2.get();
                assert!(
                    both_drained || notifier.signals() > signals_before_sleep2,
                    "sleep 2 parked with an undrained blocking response and no fresh signal"
                );
                Ok(())
            })
            .unwrap();

        if let Some(w1) = w1 {
            w1.join().unwrap();
        }
        if let Some(w2) = w2 {
            w2.join().unwrap();
        }
        let _ = flush();
        assert!(drained1.get() && drained2.get());
    });
}
