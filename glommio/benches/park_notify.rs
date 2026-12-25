//! Cost of the park/notify handshake in its four regimes.
//!
//! `park_notify park <pairs> <spinners> <seconds>`: pairs of pinned executors
//! ping-pong one message over shared channels, so the receiver parks before
//! every message (frequent parking). Plain spinner threads model other running
//! threads of the process; anything that interrupts every running thread on a
//! park shows up as lost spinner work.
//!
//! `park_notify flood <senders> <seconds> [rate_per_sender]`: pinned sender
//! executors stream messages to one receiver executor that stays busy and
//! rarely parks. Each sender is paced to a fixed rate well below the
//! receiver's capacity (default 50,000 msg/s per sender, sent in batches of
//! 256 -- small next to the channel's 1024 capacity) instead of hammering
//! `try_send` until it fails: an unpaced sender
//! fills the channel the instant the receiver falls a little behind, which
//! trips every sender into a `yield_now` and collapses into a slow regime
//! that never recovers (bimodal 17.6-19.8M msg/s vs 1.1-3.6M msg/s between
//! otherwise-identical runs). Reports sender CPU per message averaged over
//! the whole run (not per burst, which would hide the pacing sleeps), failed
//! `try_send` counts (how often the fixed rate still outran the receiver),
//! and how often the receiver actually parked (a real io_uring_enter wait),
//! read from its thread's `voluntary_ctxt_switches` rather than instrumenting
//! the reactor: cooperative task switches inside one executor thread never
//! touch the scheduler, so every count here is a real park.
//!
//! `park_notify flood-forced <senders> <seconds> [rate_per_sender]`: plain OS
//! threads hold a `Waker` for an independent task on a `Latency::Matters`
//! queue and wake it directly while the receiver executor stays busy with a
//! spin task (modelling other work on the owner executor), the same
//! foreign-wake path the lost-wakeup stress test exercises. Reports sender
//! CPU per wake, wake-to-run latency (send timestamp to the task actually
//! polling it), and the senders' write syscalls per wake, read from
//! `/proc/.../io`'s `syscw`: a latency-sensitive wake always signals the
//! owner's eventfd, so this is expected to sit near one per wake.
//!
//! `park_notify fanin <seconds_per_point> [max_workers]`: a foreground-shaped
//! mix. One main executor, pinned to the first allowed CPU, runs fixed-size
//! CPU work units between `yield_now`s (busy, rarely parks) while driving one
//! request/reply exchange per worker. Each of `workers` other executors, one
//! per remaining allowed CPU, waits for a request, does a small fixed amount
//! of work, replies (a foreign notify into the busy main executor), then parks
//! for the next request: one park and one cross-thread notify per worker
//! cycle. Sweeps worker counts 1, 2, 4, ... while below the available worker
//! CPUs, then exactly that count, always starting with a `0`-worker baseline.
//! Reports main's work rate and its CPU's function-call and reschedule IPI
//! rates, which show whether parking workers disturb threads they do not
//! notify.
use glommio::{channels::shared_channel, LocalExecutorBuilder, Placement};
use std::{
    hint::black_box,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    task::Waker,
    time::{Duration, Instant},
};

fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn tid() -> i32 {
    unsafe { libc::gettid() }
}

fn proc_task_field(field: &str, path: &str) -> u64 {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.trim().parse().ok())
        .unwrap_or(0)
}

/// Real OS-level parks of the calling thread (e.g. a blocking
/// `io_uring_enter`), as opposed to cooperative switches between tasks on the
/// same executor, which never leave this thread.
fn voluntary_parks() -> u64 {
    proc_task_field(
        "voluntary_ctxt_switches:",
        &format!("/proc/self/task/{}/status", tid()),
    )
}

/// Write syscalls issued by the calling thread so far (e.g. the eventfd write
/// in `SleepNotifier::notify`).
fn write_syscalls() -> u64 {
    proc_task_field("syscw:", &format!("/proc/self/task/{}/io", tid()))
}

fn pin(cpu: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        assert_eq!(
            libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set),
            0
        );
    }
}

fn allowed_cpus() -> Vec<usize> {
    let mut mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&mask), &mut mask) },
        0
    );
    (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &mask) })
        .collect()
}

fn percentile(xs: &mut [u64], p: f64) -> f64 {
    if xs.is_empty() {
        return f64::NAN;
    }
    xs.sort_unstable();
    xs[((xs.len() - 1) as f64 * p) as usize] as f64 / 1000.0
}

fn park(pairs: usize, spinners: usize, seconds: u64) {
    let cpus = allowed_cpus();
    assert!(cpus.len() >= 2 * pairs + spinners, "not enough CPUs");
    let stop = Arc::new(AtomicBool::new(false));
    let spin_work: Vec<_> = (0..spinners)
        .map(|i| {
            let cpu = cpus[2 * pairs + i];
            let stop = stop.clone();
            std::thread::spawn(move || {
                pin(cpu);
                let mut x = 1u64;
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..1000 {
                        x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                    }
                    n += 1;
                }
                n
            })
        })
        .collect();
    let mut handles = Vec::new();
    for p in 0..pairs {
        let (ping_tx, ping_rx) = shared_channel::new_bounded::<Instant>(1);
        let (pong_tx, pong_rx) = shared_channel::new_bounded::<Instant>(1);
        handles.push(
            LocalExecutorBuilder::new(Placement::Fixed(cpus[2 * p]))
                .spawn(move || async move {
                    let ping = ping_tx.connect().await;
                    let pong = pong_rx.connect().await;
                    let mut latencies = Vec::new();
                    let start = Instant::now();
                    let cpu0 = thread_cpu();
                    while start.elapsed() < Duration::from_secs(seconds) {
                        ping.send(Instant::now()).await.unwrap();
                        let sent = pong.recv().await.unwrap();
                        latencies.push(sent.elapsed().as_nanos() as u64);
                    }
                    (latencies, thread_cpu() - cpu0, start.elapsed())
                })
                .unwrap(),
        );
        handles.push(
            LocalExecutorBuilder::new(Placement::Fixed(cpus[2 * p + 1]))
                .spawn(move || async move {
                    let ping = ping_rx.connect().await;
                    let pong = pong_tx.connect().await;
                    let mut latencies = Vec::new();
                    let start = Instant::now();
                    let cpu0 = thread_cpu();
                    while let Some(sent) = ping.recv().await {
                        latencies.push(sent.elapsed().as_nanos() as u64);
                        if pong.send(Instant::now()).await.is_err() {
                            break;
                        }
                    }
                    (latencies, thread_cpu() - cpu0, start.elapsed())
                })
                .unwrap(),
        );
    }
    let mut latencies = Vec::new();
    let mut cpu = Duration::ZERO;
    let mut wall = Duration::ZERO;
    for h in handles {
        let (l, c, w) = h.join().unwrap();
        latencies.extend(l);
        cpu += c;
        wall = wall.max(w);
    }
    stop.store(true, Ordering::Relaxed);
    let spun: u64 = spin_work.into_iter().map(|t| t.join().unwrap()).sum();
    let messages = latencies.len() as f64;
    println!(
        "park pairs={pairs} spinners={spinners} msgs/s={:.0} exec_cpu_ns/msg={:.0} wake_us p50={:.2} p99={:.2} p999={:.2} spinner_kiters/s/thread={:.1}",
        messages / wall.as_secs_f64(),
        cpu.as_nanos() as f64 / messages,
        percentile(&mut latencies, 0.5),
        percentile(&mut latencies, 0.99),
        percentile(&mut latencies, 0.999),
        if spinners > 0 {
            spun as f64 / wall.as_secs_f64() / spinners as f64 / 1e3
        } else {
            0.0
        },
    );
}

/// Messages sent per wakeup of the pacing loop. Small relative to the
/// channel capacity (1024) so a sender never piles more than this many onto
/// it at once, large enough that the loop's wakeup (a real `timer::sleep` or
/// `yield_now`, each with its own scheduling cost) does not dominate at the
/// default rate.
const PACE_BATCH: u64 = 256;

fn flood(senders: usize, seconds: u64, rate_per_sender: u64) {
    let cpus = allowed_cpus();
    assert!(cpus.len() > senders, "not enough CPUs");
    let stop = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicU64::new(0));
    let mut receivers = Vec::new();
    let mut sends = Vec::new();
    for s in 0..senders {
        let (tx, rx) = shared_channel::new_bounded::<Instant>(1024);
        receivers.push(rx);
        let stop = stop.clone();
        sends.push(
            LocalExecutorBuilder::new(Placement::Fixed(cpus[1 + s]))
                .spawn(move || async move {
                    let tx = tx.connect().await;
                    let interval =
                        Duration::from_secs_f64(PACE_BATCH as f64 / rate_per_sender as f64);
                    let mut sent = 0u64;
                    let mut failed = 0u64;
                    let start = Instant::now();
                    let cpu0 = thread_cpu();
                    let mut next = start;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..PACE_BATCH {
                            match tx.try_send(Instant::now()) {
                                Ok(()) => sent += 1,
                                Err(_) => failed += 1,
                            }
                        }
                        next += interval;
                        let now = Instant::now();
                        if next > now {
                            glommio::timer::sleep(next - now).await;
                        } else {
                            glommio::executor().yield_now().await;
                        }
                    }
                    (sent, failed, thread_cpu() - cpu0, start.elapsed())
                })
                .unwrap(),
        );
    }
    let total = received.clone();
    let stop_rx = stop.clone();
    let receiver = LocalExecutorBuilder::new(Placement::Fixed(cpus[0]))
        .spawn(move || async move {
            let parks0 = voluntary_parks();
            let mut latencies = Vec::new();
            let mut tasks = Vec::new();
            for rx in receivers {
                let total = total.clone();
                tasks.push(glommio::spawn_local(async move {
                    let rx = rx.connect().await;
                    let mut l = Vec::new();
                    while let Some(sent) = rx.recv().await {
                        if l.len() < 1 << 20 {
                            l.push(sent.elapsed().as_nanos() as u64);
                        }
                        total.fetch_add(1, Ordering::Relaxed);
                    }
                    l
                }));
            }
            let stop = stop_rx.clone();
            let busy = glommio::spawn_local(async move {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..2000 {
                        x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                    }
                    glommio::executor().yield_now().await;
                }
            });
            for t in tasks {
                latencies.extend(t.await);
            }
            busy.await;
            (latencies, voluntary_parks() - parks0)
        })
        .unwrap();
    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    let mut sent = 0;
    let mut failed = 0;
    let mut send_cpu = Duration::ZERO;
    for s in sends {
        let (n, f, c, _) = s.join().unwrap();
        sent += n;
        failed += f;
        send_cpu += c;
    }
    let (mut latencies, parks) = receiver.join().unwrap();
    println!(
        "flood senders={senders} rate/sender={rate_per_sender} msgs/s={:.0} sender_cpu_ns/msg={:.1} failed_try_send={failed} receiver_parks={parks} delivery_us p50={:.2} p99={:.2}",
        received.load(Ordering::Relaxed) as f64 / seconds as f64,
        send_cpu.as_nanos() as f64 / sent.max(1) as f64,
        percentile(&mut latencies, 0.5),
        percentile(&mut latencies, 0.99),
    );
}

struct ForcedSlot {
    waker: Mutex<Option<Waker>>,
    /// Nanoseconds since `epoch` the last wake was sent, 0 if none is
    /// pending, `u64::MAX` to ask the task to stop.
    sent_ns: AtomicU64,
}

fn flood_forced(senders: usize, seconds: u64, rate_per_sender: u64) {
    let cpus = allowed_cpus();
    assert!(!cpus.is_empty());
    let epoch = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let slots: Vec<Arc<ForcedSlot>> = (0..senders)
        .map(|_| {
            Arc::new(ForcedSlot {
                waker: Mutex::new(None),
                sent_ns: AtomicU64::new(0),
            })
        })
        .collect();
    let latencies_ns: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));

    let receiver = {
        let slots = slots.clone();
        let stop = stop.clone();
        let latencies_ns = latencies_ns.clone();
        LocalExecutorBuilder::new(Placement::Fixed(cpus[0]))
            .spawn(move || async move {
                let ex = glommio::executor();
                let mut tasks = Vec::new();
                for slot in slots {
                    let latencies_ns = latencies_ns.clone();
                    let tq = ex.create_task_queue(
                        glommio::Shares::default(),
                        glommio::Latency::Matters(Duration::from_micros(100)),
                        "forced",
                    );
                    tasks.push(
                        glommio::spawn_local_into(
                            async move {
                                let mut local = Vec::new();
                                loop {
                                    let sent_ns = std::future::poll_fn(|cx| {
                                        *slot.waker.lock().unwrap() = Some(cx.waker().clone());
                                        match slot.sent_ns.swap(0, Ordering::Acquire) {
                                            0 => std::task::Poll::Pending,
                                            s => std::task::Poll::Ready(s),
                                        }
                                    })
                                    .await;
                                    if sent_ns == u64::MAX {
                                        break;
                                    }
                                    let now_ns = epoch.elapsed().as_nanos() as u64;
                                    local.push(now_ns.saturating_sub(sent_ns));
                                }
                                latencies_ns.lock().unwrap().append(&mut local);
                            },
                            tq,
                        )
                        .unwrap(),
                    );
                }
                let busy = glommio::spawn_local(async move {
                    let mut x = 1u64;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..2000 {
                            x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                        }
                        glommio::executor().yield_now().await;
                    }
                });
                for t in tasks {
                    t.await;
                }
                busy.await;
            })
            .unwrap()
    };

    let interval = Duration::from_secs_f64(1.0 / rate_per_sender as f64);
    let sender_threads: Vec<_> = slots
        .iter()
        .cloned()
        .map(|slot| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let cpu0 = thread_cpu();
                let io0 = write_syscalls();
                let mut woken = 0u64;
                let mut next = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let now_ns = epoch.elapsed().as_nanos() as u64;
                    slot.sent_ns.store(now_ns.max(1), Ordering::Release);
                    if let Some(w) = slot.waker.lock().unwrap().clone() {
                        w.wake();
                        woken += 1;
                    }
                    next += interval;
                    let now = Instant::now();
                    if next > now {
                        std::thread::sleep(next - now);
                    }
                }
                slot.sent_ns.store(u64::MAX, Ordering::Release);
                if let Some(w) = slot.waker.lock().unwrap().clone() {
                    w.wake();
                }
                (woken, thread_cpu() - cpu0, write_syscalls() - io0)
            })
        })
        .collect();

    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    receiver.join().unwrap();

    let mut woken = 0u64;
    let mut sender_cpu = Duration::ZERO;
    let mut eventfd_writes = 0u64;
    for t in sender_threads {
        let (w, c, writes) = t.join().unwrap();
        woken += w;
        sender_cpu += c;
        eventfd_writes += writes;
    }
    let mut latencies = latencies_ns.lock().unwrap().clone();
    println!(
        "flood-forced senders={senders} rate/sender={rate_per_sender} wakes/s={:.0} sender_cpu_ns/wake={:.1} eventfd_writes/wake={:.4} wake_to_run_us p50={:.2} p99={:.2} p999={:.2}",
        woken as f64 / seconds as f64,
        sender_cpu.as_nanos() as f64 / woken.max(1) as f64,
        eventfd_writes as f64 / woken.max(1) as f64,
        percentile(&mut latencies, 0.5),
        percentile(&mut latencies, 0.99),
        percentile(&mut latencies, 0.999),
    );
}

/// The first CPU's function-call (`CAL`) and reschedule (`RES`) interrupt
/// counts from `/proc/interrupts`.
fn cpu0_ipi_counts() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/interrupts").unwrap_or_default();
    let mut cal = 0u64;
    let mut res = 0u64;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let field = |rest: &str| {
            rest.split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };
        if let Some(rest) = trimmed.strip_prefix("CAL:") {
            cal = field(rest);
        } else if let Some(rest) = trimmed.strip_prefix("RES:") {
            res = field(rest);
        }
    }
    (cal, res)
}

/// One run of the fan-in shape at a fixed worker count. `0` workers is the
/// undisturbed baseline every other count is reported against.
///
/// Main runs with a 200 us preempt timer: a continuously busy default queue
/// would only notice a reply queued by a worker once per default preempt
/// timer, which a latency-sensitive foreground does not accept.
fn fanin_once(workers: usize, worker_cpus: &[usize], main_cpu: usize, seconds: u64) {
    let stop = Arc::new(AtomicBool::new(false));
    let messages = Arc::new(AtomicU64::new(0));
    let latencies_ns: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let epoch = Instant::now();

    let mut req_txs = Vec::new();
    let mut reply_rxs = Vec::new();
    let mut worker_handles = Vec::new();
    for &cpu in worker_cpus.iter().take(workers) {
        let (req_tx, req_rx) = shared_channel::new_bounded::<u64>(1);
        let (reply_tx, reply_rx) = shared_channel::new_bounded::<u64>(1);
        req_txs.push(req_tx);
        reply_rxs.push(reply_rx);
        worker_handles.push(
            LocalExecutorBuilder::new(Placement::Fixed(cpu))
                .spawn(move || async move {
                    let req = req_rx.connect().await;
                    let reply = reply_tx.connect().await;
                    let parks0 = voluntary_parks();
                    let mut cycles = 0u64;
                    while req.recv().await.is_some() {
                        let mut x = cycles;
                        for _ in 0..200 {
                            x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                        }
                        black_box(x);
                        let now_ns = epoch.elapsed().as_nanos() as u64;
                        if reply.send(now_ns).await.is_err() {
                            break;
                        }
                        cycles += 1;
                    }
                    (cycles, voluntary_parks() - parks0)
                })
                .unwrap(),
        );
    }

    let units = Arc::new(AtomicU64::new(0));
    let (ipi0_cal, ipi0_res) = cpu0_ipi_counts();
    let main_units = units.clone();
    let main_messages = messages.clone();
    let main_latencies = latencies_ns.clone();
    let main_stop = stop.clone();
    let main = LocalExecutorBuilder::new(Placement::Fixed(main_cpu))
        .preempt_timer(Duration::from_micros(200))
        .spawn(move || async move {
            let mut drivers = Vec::new();
            for (req_tx, reply_rx) in req_txs.into_iter().zip(reply_rxs) {
                let messages = main_messages.clone();
                let latencies = main_latencies.clone();
                let stop = main_stop.clone();
                drivers.push(glommio::spawn_local(async move {
                    let req = req_tx.connect().await;
                    let reply = reply_rx.connect().await;
                    let mut local = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        if req.send(0).await.is_err() {
                            break;
                        }
                        let Some(sent_ns) = reply.recv().await else {
                            break;
                        };
                        let now_ns = epoch.elapsed().as_nanos() as u64;
                        local.push(now_ns.saturating_sub(sent_ns));
                        messages.fetch_add(1, Ordering::Relaxed);
                    }
                    latencies.lock().unwrap().append(&mut local);
                }));
            }
            let stop = main_stop.clone();
            let busy = glommio::spawn_local(async move {
                let mut x = 1u64;
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..2000 {
                        x = black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                    }
                    n += 1;
                    glommio::executor().yield_now().await;
                }
                main_units.store(n, Ordering::Relaxed);
            });
            glommio::timer::sleep(Duration::from_secs(seconds)).await;
            main_stop.store(true, Ordering::Relaxed);
            for d in drivers {
                d.await;
            }
            busy.await;
        })
        .unwrap();
    main.join().unwrap();
    let (ipi1_cal, ipi1_res) = cpu0_ipi_counts();

    let mut cycles = 0u64;
    let mut parks = 0u64;
    for h in worker_handles {
        let (c, p) = h.join().unwrap();
        cycles += c;
        parks += p;
    }
    let mut latencies = latencies_ns.lock().unwrap().clone();
    println!(
        "fanin workers={workers} work_units/s={:.0} msgs/s={:.0} worker_parks/s={:.0} \
cpu0_cal_ipi/s={:.1} cpu0_res_ipi/s={:.1} wake_to_run_us p50={:.2} p99={:.2}",
        units.load(Ordering::Relaxed) as f64 / seconds as f64,
        messages.load(Ordering::Relaxed) as f64 / seconds as f64,
        parks as f64 / seconds as f64,
        (ipi1_cal.saturating_sub(ipi0_cal)) as f64 / seconds as f64,
        (ipi1_res.saturating_sub(ipi0_res)) as f64 / seconds as f64,
        percentile(&mut latencies, 0.5),
        percentile(&mut latencies, 0.99),
    );
    assert!(cycles > 0 || workers == 0);
}

/// Sweeps worker counts from the process's own allowed-CPU set: 1, then
/// doubling while still below the available worker CPUs `W` (every allowed
/// CPU other than `main_cpu`), then exactly `W`. An optional cap clamps the
/// top of the sweep (still clamped to `W`); the default sweeps all of it.
/// `0` is always run first as the undisturbed baseline.
fn fanin_sweep(seconds: u64, max_workers: Option<usize>) {
    let cpus = allowed_cpus();
    if cpus.len() < 2 {
        println!("fanin: only {} allowed CPU(s), need at least 2 (one for main, one for a worker); skipping", cpus.len());
        return;
    }
    let main_cpu = cpus[0];
    let worker_cpus = &cpus[1..];
    let available = worker_cpus.len();
    let cap = max_workers.unwrap_or(available).min(available);

    let mut sweep = vec![0usize];
    let mut n = 1usize;
    while n < cap {
        sweep.push(n);
        n *= 2;
    }
    if cap >= 1 && sweep.last() != Some(&cap) {
        sweep.push(cap);
    }

    println!("fanin: main_cpu={main_cpu} available_worker_cpus={available} sweep={sweep:?}");
    for n in sweep {
        fanin_once(n, worker_cpus, main_cpu, seconds);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize, d: u64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    match args.get(1).map(String::as_str) {
        Some("flood") => flood(arg(2, 4) as usize, arg(3, 3), arg(4, 50_000)),
        Some("flood-forced") => flood_forced(arg(2, 4) as usize, arg(3, 3), arg(4, 10_000)),
        Some("fanin") => fanin_sweep(arg(2, 3), args.get(3).and_then(|s| s.parse().ok())),
        _ => park(arg(2, 4) as usize, arg(3, 8) as usize, arg(4, 3)),
    }
}
