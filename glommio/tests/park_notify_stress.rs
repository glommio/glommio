//! Lost-wakeup stress for the park/notify handshake.
//!
//! Every exchange below leaves the receiving executor with nothing to run, so
//! it parks between messages and the sender must observe that and write the
//! eventfd. A lost wakeup would strand the receiver until its 1 s timer
//! fires, which fails the test. `GLOMMIO_PARK_STRESS_SECS` lengthens each run
//! (default 3 s).
//!
//! The tests detect an ordering bug between the owner publishing that it is
//! about to sleep and its last sweep for work, as in `SleepNotifier`'s
//! `sleep_unless_woken`: running the sweep before the sleep flag is published
//! fails `shared_channel_ping_pong_never_loses_a_wakeup`. They cannot see a
//! missing `SeqCst` fence on x86-64, where the hardware already orders a
//! thread's own stores before its later loads; the loom models in
//! `src/sys/loom_tests.rs` cover that ordering independent of the
//! architecture.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    task::Waker,
    time::{Duration, Instant},
};

use glommio::{channels::shared_channel, timer, LocalExecutorBuilder, Placement};

const LIMIT: Duration = Duration::from_secs(1);

fn seconds() -> Duration {
    Duration::from_secs(
        std::env::var("GLOMMIO_PARK_STRESS_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3),
    )
}

/// Pairs of executors ping-pong one message at a time over shared channels.
#[test]
fn shared_channel_ping_pong_never_loses_a_wakeup() {
    const PAIRS: usize = 4;
    let run_for = seconds();
    let worst = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    for _ in 0..PAIRS {
        let (ping_tx, ping_rx) = shared_channel::new_bounded::<Instant>(1);
        let (pong_tx, pong_rx) = shared_channel::new_bounded::<Instant>(1);
        let worst_a = worst.clone();
        threads.push(
            LocalExecutorBuilder::new(Placement::Unbound)
                .spawn(move || async move {
                    let ping = ping_tx.connect().await;
                    let pong = pong_rx.connect().await;
                    let start = Instant::now();
                    let mut rounds = 0u64;
                    while start.elapsed() < run_for {
                        ping.send(Instant::now()).await.unwrap();
                        let sent = timer::timeout(LIMIT, async { Ok(pong.recv().await) })
                            .await
                            .expect("pong wakeup lost")
                            .unwrap();
                        worst_a.fetch_max(sent.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        rounds += 1;
                    }
                    drop(ping);
                    rounds
                })
                .unwrap(),
        );
        let worst_b = worst.clone();
        threads.push(
            LocalExecutorBuilder::new(Placement::Unbound)
                .spawn(move || async move {
                    let ping = ping_rx.connect().await;
                    let pong = pong_tx.connect().await;
                    let mut rounds = 0u64;
                    loop {
                        let received = timer::timeout(LIMIT, async { Ok(ping.recv().await) })
                            .await
                            .expect("ping wakeup lost");
                        let Some(sent) = received else { break };
                        worst_b.fetch_max(sent.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        pong.send(Instant::now()).await.unwrap();
                        rounds += 1;
                    }
                    rounds
                })
                .unwrap(),
        );
    }
    let rounds: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert!(rounds > 0);
    assert!(Duration::from_nanos(worst.load(Ordering::Relaxed)) < LIMIT);
}

struct TurnTaker {
    turn: AtomicU64,
    waker: std::sync::Mutex<Option<Waker>>,
    done: AtomicBool,
}

impl TurnTaker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            turn: AtomicU64::new(0),
            waker: std::sync::Mutex::new(None),
            done: AtomicBool::new(false),
        })
    }
}

/// Alternates turns with one remote waker thread, failing after `LIMIT` of
/// silence. Shared by the single-waker and fan-in tests below.
async fn take_turns(shared: Arc<TurnTaker>, run_for: Duration) -> u64 {
    let mut rounds = 0u64;
    let start = Instant::now();
    while start.elapsed() < run_for {
        let expected = rounds * 2 + 1;
        timer::timeout(LIMIT, async {
            std::future::poll_fn(|cx| {
                *shared.waker.lock().unwrap() = Some(cx.waker().clone());
                if shared.turn.load(Ordering::Acquire) >= expected {
                    std::task::Poll::Ready(Ok(()))
                } else {
                    std::task::Poll::Pending
                }
            })
            .await
        })
        .await
        .expect("foreign wakeup lost");
        shared.turn.store(expected + 1, Ordering::Release);
        rounds += 1;
    }
    shared.done.store(true, Ordering::Release);
    rounds
}

fn turn_taking_waker_thread(remote: Arc<TurnTaker>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut turn = 0u64;
        while !remote.done.load(Ordering::Acquire) {
            if remote.turn.load(Ordering::Acquire) == turn {
                remote.turn.store(turn + 1, Ordering::Release);
                if let Some(waker) = remote.waker.lock().unwrap().take() {
                    waker.wake();
                }
                turn += 2;
            } else {
                std::hint::spin_loop();
            }
        }
    })
}

/// Plain threads wake parked executor tasks through their `Waker`
/// (the foreign-wake queue), alternating ordinary and latency-sensitive queues.
#[test]
fn foreign_waker_ping_pong_never_loses_a_wakeup() {
    const PAIRS: usize = 4;
    let run_for = seconds();
    let mut threads = Vec::new();
    for pair in 0..PAIRS {
        let shared = TurnTaker::new();
        let remote = shared.clone();
        let latency = if pair % 2 == 0 {
            glommio::Latency::NotImportant
        } else {
            glommio::Latency::Matters(Duration::from_millis(1))
        };
        let executor = LocalExecutorBuilder::new(Placement::Unbound)
            .spawn(move || async move {
                let tq = glommio::executor().create_task_queue(
                    glommio::Shares::default(),
                    latency,
                    "stress",
                );
                glommio::spawn_local_into(take_turns(shared, run_for), tq)
                    .unwrap()
                    .await
            })
            .unwrap();
        let waker_thread = turn_taking_waker_thread(remote);
        threads.push((executor, waker_thread));
    }
    for (executor, waker_thread) in threads {
        assert!(executor.join().unwrap() > 0);
        waker_thread.join().unwrap();
    }
}

/// Four waker threads per executor each wake their own independent task while
/// the owner drains its single foreign-wake queue in one pass, stressing
/// concurrent pushes from multiple remote threads into one `SleepNotifier`
/// rather than the single-waker case above.
#[test]
fn fan_in_foreign_wakers_never_lose_a_wakeup() {
    const EXECUTORS: usize = 2;
    const WAKERS_PER_EXECUTOR: usize = 4;
    let run_for = seconds();
    let mut executors = Vec::new();
    for _ in 0..EXECUTORS {
        let shareds: Vec<_> = (0..WAKERS_PER_EXECUTOR).map(|_| TurnTaker::new()).collect();
        let remote_shareds = shareds.clone();
        let executor = LocalExecutorBuilder::new(Placement::Unbound)
            .spawn(move || async move {
                let ex = glommio::executor();
                let mut tasks = Vec::new();
                for (i, shared) in shareds.into_iter().enumerate() {
                    let latency = if i % 2 == 0 {
                        glommio::Latency::NotImportant
                    } else {
                        glommio::Latency::Matters(Duration::from_millis(1))
                    };
                    let tq = ex.create_task_queue(glommio::Shares::default(), latency, "fan-in");
                    tasks.push(glommio::spawn_local_into(take_turns(shared, run_for), tq).unwrap());
                }
                let mut total = 0u64;
                for t in tasks {
                    total += t.await;
                }
                total
            })
            .unwrap();
        let waker_threads: Vec<_> = remote_shareds
            .into_iter()
            .map(turn_taking_waker_thread)
            .collect();
        executors.push((executor, waker_threads));
    }
    for (executor, waker_threads) in executors {
        assert!(executor.join().unwrap() > 0);
        for t in waker_threads {
            t.join().unwrap();
        }
    }
}
