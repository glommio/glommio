//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! A buffered stream reading through a multishot receive, from the stream's
//! side: what it sees is the same byte stream, whatever the kernel's buffers
//! are doing underneath.

use super::{Preallocated, TcpListener, TcpStream};
use crate::{timer::Timer, LocalExecutorBuilder, Placement};
use futures_lite::{
    future::poll_once,
    io::{AsyncReadExt, AsyncWriteExt},
};
use std::time::Duration;

/// An executor with `count` provided buffers of `size` bytes.
fn executor(count: usize, size: usize) -> crate::LocalExecutor {
    LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(crate::RecvBuffers::exact(count, size))
        .make()
        .unwrap()
}

/// A connected pair on loopback, the accepted side buffered with `rx`.
async fn pair(rx: Preallocated) -> (TcpStream, TcpStream<Preallocated>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let writer = TcpStream::connect(addr).await.unwrap();
    let reader = listener.accept().await.unwrap().buffered_with(rx);
    (writer, reader)
}

fn buffers_held() -> usize {
    crate::executor()
        .reactor()
        .sys
        .recv_buffers()
        .map(|b| b.borrow().held())
        .unwrap_or(0)
}

/// Messages come out in order and whole, and every kernel buffer goes back
/// once its bytes are consumed.
#[test]
fn reads_arrive_in_order_and_give_their_buffers_back() {
    executor(8, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(256)).await;
        for i in 0..20u8 {
            writer.write_all(&[i; 10]).await.unwrap();
            let mut got = [0u8; 10];
            reader.read_exact(&mut got).await.unwrap();
            assert_eq!(got, [i; 10]);
        }
        assert_eq!(
            buffers_held(),
            0,
            "a consumed arrival still holds its buffer"
        );
    });
}

/// A reader waiting while another connection holds every buffer waits on a
/// plain read instead of re-arming into the empty pool on every pass, and
/// goes back to multishot once data comes and the buffers are back.
#[test]
fn a_reader_waits_quietly_while_the_buffers_are_all_held() {
    executor(2, 32).run(async {
        let (mut hog_writer, mut hog) = pair(Preallocated::new(256)).await;
        let (mut writer, mut reader) = pair(Preallocated::new(256)).await;
        hog_writer.write_all(&[1; 64]).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert_eq!(buffers_held(), 2, "the hog should hold the whole pool");

        let exhausted = || {
            crate::executor()
                .io_stats()
                .all_rings()
                .recv_buffers_exhausted()
        };
        let before = exhausted();
        let late = crate::spawn_local(async move {
            Timer::new(Duration::from_millis(100)).await;
            writer.write_all(b"late").await.unwrap();
            writer
        });
        let mut got = [0u8; 4];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"late");
        let spins = exhausted() - before;
        assert!(
            spins <= 4,
            "the waiting reader ran into the empty pool {spins} times in 100ms"
        );

        let mut drained = [0u8; 64];
        hog.read_exact(&mut drained).await.unwrap();
        let mut writer = late.await;
        writer.write_all(b"again").await.unwrap();
        let mut got = [0u8; 5];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"again");
        assert!(
            reader.multishot_armed(),
            "the reader went back to multishot"
        );
    });
}

/// A read at least as large as the stream's buffer normally goes straight
/// to the socket, but not while multishot is parked: it has to go through
/// the parked fill, which re-arms multishot once data comes.
#[test]
fn a_large_read_while_parked_re_arms_multishot() {
    executor(4, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(256)).await;
        reader.park_multishot();
        writer.write_all(&[3; 64]).await.unwrap();
        let mut got = [0u8; 512];
        let n = reader.read(&mut got).await.unwrap();
        assert!(n > 0 && got[..n].iter().all(|b| *b == 3));
        assert!(
            reader.multishot_armed() && !reader.multishot_parked(),
            "a large read bypassed the parked fill and left multishot parked"
        );
    });
}

/// End of file while parked leaves the stream unparked as well as done.
#[test]
fn end_of_file_while_parked_unparks() {
    executor(4, 64).run(async {
        let (writer, mut reader) = pair(Preallocated::new(256)).await;
        reader.park_multishot();
        drop(writer);
        let mut got = [0u8; 16];
        assert_eq!(reader.read(&mut got).await.unwrap(), 0);
        assert!(
            !reader.multishot_parked(),
            "end of file left multishot parked"
        );
    });
}

/// A stream buffer smaller than a kernel buffer drains one arrival in
/// several steps without losing or reordering anything.
#[test]
fn a_small_stream_buffer_drains_a_large_arrival_in_steps() {
    executor(4, 1024).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(16)).await;
        let message: Vec<u8> = (0..200u8).collect();
        writer.write_all(&message).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let mut got = vec![0u8; 200];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(got, message);
        assert_eq!(buffers_held(), 0);
    });
}

/// More arrivals than buffers: the kernel ends the request with ENOBUFS, the
/// stream takes what is there, re-arms, and the reader never notices.
#[test]
fn running_out_of_buffers_is_invisible_to_the_reader() {
    executor(2, 32).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(256)).await;
        let mut expected = Vec::new();
        for i in 0..6u8 {
            writer.write_all(&[i; 8]).await.unwrap();
            expected.extend_from_slice(&[i; 8]);
            Timer::new(Duration::from_millis(5)).await;
        }
        let mut got = vec![0u8; expected.len()];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(got, expected);

        writer.write_all(b"after").await.unwrap();
        let mut got = [0u8; 5];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"after");
        assert_eq!(buffers_held(), 0);
        assert!(
            crate::executor()
                .io_stats()
                .all_rings()
                .recv_buffers_exhausted()
                >= 1,
            "running dry was not counted"
        );
    });
}

/// End of file arrives through the same request and reads as zero.
#[test]
fn end_of_file_reads_as_zero() {
    executor(4, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        writer.write_all(b"last").await.unwrap();
        drop(writer);
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"last");
        let mut again = [0u8; 1];
        assert_eq!(reader.read(&mut again).await.unwrap(), 0);
    });
}

/// A read larger than the stream buffer used to go to the socket directly;
/// with a request in flight it must not, and still returns the bytes in order.
#[test]
fn a_read_larger_than_the_buffer_keeps_order() {
    executor(8, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(32)).await;
        let message: Vec<u8> = (0..255u8).collect();
        writer.write_all(&message).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let mut got = vec![0u8; message.len()];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(got, message);
    });
}

/// `peek` sees queued arrivals without consuming them.
#[test]
fn peek_sees_queued_arrivals_and_consumes_nothing() {
    executor(8, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        writer.write_all(b"peekaboo").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let mut peeked = [0u8; 4];
        assert_eq!(reader.peek(&mut peeked).await.unwrap(), 4);
        assert_eq!(&peeked, b"peek");
        let mut got = [0u8; 8];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"peekaboo");
    });
}

/// The read timeout applies while the request waits for an arrival.
#[test]
fn read_timeout_fires_while_waiting_on_the_request() {
    executor(8, 64).run(async {
        let (_writer, mut reader) = pair(Preallocated::default()).await;
        reader
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut got = [0u8; 1];
        let err = reader.read(&mut got).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    });
}

/// A read that waited, then was served through the socket because the
/// kernel ran out of buffers, cancels its timeout like any other: a later
/// read must not time out on a deadline left over from the earlier wait.
#[test]
fn a_read_served_after_running_dry_cancels_its_timeout() {
    executor(1, 64).run(async {
        let (mut hog_writer, _hog) = pair(Preallocated::default()).await;
        hog_writer.write_all(b"x").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert_eq!(buffers_held(), 1);

        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        reader
            .set_read_timeout(Some(Duration::from_millis(60)))
            .unwrap();
        let mut got = [0u8; 1];
        assert!(poll_once(reader.read(&mut got)).await.is_none());
        writer.write_all(b"y").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert_eq!(reader.read(&mut got).await.unwrap(), 1);

        Timer::new(Duration::from_millis(100)).await;
        assert!(
            poll_once(reader.read(&mut got)).await.is_none(),
            "the read timed out on the deadline of a read already served"
        );
    });
}

/// Dropping a stream with arrivals still queued gives their buffers back.
#[test]
fn dropping_a_stream_returns_its_queued_buffers() {
    executor(8, 64).run(async {
        let (mut writer, reader) = pair(Preallocated::default()).await;
        for _ in 0..3 {
            writer.write_all(b"queued").await.unwrap();
            Timer::new(Duration::from_millis(5)).await;
        }
        drop(reader);
        Timer::new(Duration::from_millis(20)).await;
        assert_eq!(buffers_held(), 0);
    });
}

/// Without a buffer pool the buffered stream reads exactly as it did.
#[test]
fn without_buffers_the_stream_reads_the_old_way() {
    executor(0, 0).run(async {
        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        writer.write_all(b"plain").await.unwrap();
        let mut got = [0u8; 5];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"plain");
    });
}

/// An arrival the reactor has not looked at yet is still seen on the first
/// poll: the stream reaps the ring inline instead of waiting for a pass.
#[test]
fn an_arrival_already_posted_is_ready_on_the_first_poll() {
    executor(8, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        writer.write_all(b"now").await.unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let mut got = [0u8; 3];
        let polled = poll_once(reader.read(&mut got)).await;
        assert_eq!(
            polled.map(|r| r.unwrap()),
            Some(3),
            "read suspended with data posted"
        );
        assert_eq!(&got, b"now");
    });
}

/// A reap that took only the stream's own arrival asks for nothing: a pass
/// per message is what a pipeline cannot afford.
#[test]
fn an_inline_reap_of_an_arrival_alone_asks_for_no_pass() {
    LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(crate::RecvBuffers::exact(8, 64))
        .preempt_timer(Duration::from_secs(10))
        .make()
        .unwrap()
        .run(async {
            let (mut writer, mut reader) = pair(Preallocated::default()).await;
            Timer::new(Duration::from_millis(5)).await;
            writer.write_all(b"x").await.unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let mut got = [0u8; 1];
            poll_once(reader.read(&mut got)).await.unwrap().unwrap();
            assert!(
                !crate::executor().need_preempt(),
                "a reap of the stream's own arrival asked for a pass"
            );
        });
}

/// Arrivals that are already queued come out of one fill together, not one
/// per poll: a pipeline's replies sit in the socket as a dozen completions
/// and a reader must not pay a round trip for each.
#[test]
fn one_fill_takes_every_queued_arrival_that_fits() {
    use futures_lite::io::AsyncBufReadExt;
    executor(32, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(4096)).await;
        for i in 0..12u8 {
            writer.write_all(&[i; 48]).await.unwrap();
            Timer::new(Duration::from_millis(3)).await;
        }
        let filled = reader.fill_buf().await.unwrap().len();
        assert_eq!(
            filled,
            12 * 48,
            "a fill returned one arrival of the dozen queued"
        );
    });
}

/// A message larger than a kernel buffer comes back whole and in order
/// through the stream, whether the kernel bundled it or split it.
#[test]
fn a_message_spanning_kernel_buffers_reads_whole() {
    executor(8, 32).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(4096)).await;
        let message: Vec<u8> = (0..120u8).collect();
        writer.write_all(&message).await.unwrap();
        let mut got = vec![0u8; message.len()];
        reader.read_exact(&mut got).await.unwrap();
        assert_eq!(got, message);
        assert_eq!(buffers_held(), 0);
    });
}

/// A task queue that keeps the core busy for `for_how_long`, yielding at
/// every slice, so the reactor never sleeps and every pass comes from the
/// preempt timer: the regime in which a reply has to be found by the pass.
fn burn(for_how_long: Duration) -> crate::Task<()> {
    let queue = crate::executor().create_task_queue(
        crate::Shares::Static(1),
        crate::Latency::NotImportant,
        "burner",
    );
    crate::spawn_local_into(
        async move {
            let until = std::time::Instant::now() + for_how_long;
            while std::time::Instant::now() < until {
                crate::yield_if_needed().await;
            }
        },
        queue,
    )
    .unwrap()
}

/// Fan-in under stress, with peeks: twelve connections writing chunks that
/// span buffers, a quarter of the readers dropped mid-stream with arrivals
/// queued, and every third reader peeking before it reads. Every byte must
/// come out in order, through the peek as much as the read, and every
/// buffer must come back. A peek that waited on the socket beside the armed
/// receive saw the bytes behind the ones the request was taking, three runs
/// in three.
#[test]
fn fan_in_with_peeks_and_dropped_readers_keeps_order_and_buffers() {
    use std::io::Write as _;
    for round in 0..3u64 {
        executor(8, 64).run(async move {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            const CONNS: usize = 12;
            let writers = std::thread::spawn(move || {
                let mut socks: Vec<_> = (0..CONNS)
                    .map(|_| std::net::TcpStream::connect(addr).unwrap())
                    .collect();
                let mut seed = round.wrapping_mul(6364136223846793005).wrapping_add(1);
                let mut sent = [0usize; CONNS];
                for _ in 0..400 {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let c = (seed >> 33) as usize % CONNS;
                    let len = 1 + (seed >> 40) as usize % 300;
                    let chunk: Vec<u8> = (0..len).map(|i| ((sent[c] + i) % 251) as u8).collect();
                    if socks[c].write_all(&chunk).is_ok() {
                        sent[c] += len;
                    }
                    if seed % 7 == 0 {
                        std::thread::sleep(Duration::from_micros(50));
                    }
                }
            });
            let mut tasks = vec![];
            for i in 0..CONNS {
                let reader = listener
                    .accept()
                    .await
                    .unwrap()
                    .buffered_with(Preallocated::new(97));
                tasks.push(crate::spawn_local(async move {
                    let mut reader = reader;
                    let mut got = 0usize;
                    let mut buf = [0u8; 113];
                    let quit_at = if i % 4 == 0 { 500 } else { usize::MAX };
                    loop {
                        if got >= quit_at {
                            return;
                        }
                        if i % 3 == 0 {
                            let mut p = [0u8; 50];
                            let n = reader.peek(&mut p).await.unwrap();
                            let want: Vec<u8> = (0..n).map(|k| ((got + k) % 251) as u8).collect();
                            assert_eq!(
                                &p[..n],
                                &want[..],
                                "round {round}: a peek on connection {i} at byte {got} was out of order"
                            );
                        }
                        let n = reader.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        for (k, b) in buf[..n].iter().enumerate() {
                            assert_eq!(*b, ((got + k) % 251) as u8, "connection {i} byte {}", got + k);
                        }
                        got += n;
                    }
                }));
            }
            for t in tasks {
                t.await;
            }
            writers.join().unwrap();
            Timer::new(Duration::from_millis(20)).await;
            let mut woke = 0;
            crate::executor().reactor().sys.poll_io(&mut woke).unwrap();
            assert_eq!(buffers_held(), 0, "round {round}: buffers leaked");
        });
    }
}

/// A reply that lands while a CPU-bound queue runs its slice is seen on the
/// pass that ends the slice, not the one after: the stream's own entry a
/// slice ago does not excuse the pass from entering. The reader parks right
/// after a pass, so a reply sent a few milliseconds later lands in that
/// same slice: the pass that ends it finds the reply, or the next one does,
/// a slice later. Measured at 32 ms against 52 ms with a 20 ms slice; the
/// bound sits between.
#[test]
fn a_reply_beside_a_cpu_bound_queue_waits_one_slice_not_two() {
    use std::time::Instant;
    const SLICE: Duration = Duration::from_millis(20);
    LocalExecutorBuilder::new(Placement::Unbound)
        .recv_buffers(crate::RecvBuffers::exact(8, 64))
        .preempt_timer(SLICE)
        .make()
        .unwrap()
        .run(async {
            let (writer, mut reader) = pair(Preallocated::default()).await;
            let burner = burn(SLICE * 20);
            let fd = std::os::fd::AsRawFd::as_raw_fd(&writer);
            let mut total = Duration::ZERO;
            let phases = [2u64, 6, 10, 14];
            for phase in phases {
                let sender = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(phase));
                    let at = Instant::now();
                    let n = unsafe { libc::send(fd, b"x".as_ptr() as *const _, 1, 0) };
                    assert_eq!(n, 1);
                    at
                });
                let mut got = [0u8; 1];
                reader.read_exact(&mut got).await.unwrap();
                let seen = Instant::now();
                total += seen.duration_since(sender.join().unwrap());
            }
            burner.await;
            let mean = total / phases.len() as u32;
            assert!(
                mean < SLICE * 2,
                "replies waited {mean:?} on average beside a CPU-bound queue with a {SLICE:?} slice"
            );
            drop(writer);
        });
}

/// A connection nobody reads must not take every buffer: once its queue
/// holds more than its owner can take, its request is cancelled and the
/// socket backs up to the peer, while every other connection on the
/// executor keeps reading without running dry. Reading it later gets every
/// byte in order, through a re-armed request. The flood comes as small
/// writes a moment apart, since one bundle takes whatever the socket holds
/// at that moment and the ceiling acts between bundles.
///
/// The writes come from the executor's own thread, each followed by a
/// timer, so every write is received and its completion seen before the
/// next is sent. A writer on another thread races the executor instead: a
/// starved executor finds several writes waiting in the socket and takes
/// them in one bundle, and the bound below then measures the machine's
/// load rather than the ceiling. So this exercises the ceiling between
/// reaps only: an executor that stalls while the flood arrives can still
/// exceed it, as the docs on `LocalExecutorBuilder::recv_buffers` say.
#[test]
fn an_unread_connection_is_throttled_and_the_others_keep_their_buffers() {
    executor(16, 64).run(async {
        let (flooder, unread) = pair(Preallocated::new(256)).await;
        let (mut writer, mut reader) = pair(Preallocated::default()).await;
        let flood: Vec<u8> = (0..4000u32).map(|i| (i % 251) as u8).collect();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&flooder);
        for chunk in flood.chunks(100) {
            let n = unsafe { libc::send(fd, chunk.as_ptr() as *const _, chunk.len(), 0) };
            assert_eq!(n, chunk.len() as isize, "loopback refused a flood write");
            Timer::new(Duration::from_millis(1)).await;
        }
        let held = buffers_held();
        assert!(
            held <= 8,
            "the unread connection took {held} of 16 buffers; its ceiling is 256 bytes, four"
        );

        for i in 0..20u8 {
            writer.write_all(&[i; 32]).await.unwrap();
            let mut got = [0u8; 32];
            reader.read_exact(&mut got).await.unwrap();
            assert_eq!(got, [i; 32]);
        }
        assert_eq!(
            crate::executor()
                .io_stats()
                .all_rings()
                .recv_buffers_exhausted(),
            0,
            "the readers ran dry beside an unread connection"
        );

        let mut unread = unread;
        let mut got = vec![0u8; 4000];
        unread.read_exact(&mut got).await.unwrap();
        assert!(
            got.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8),
            "the throttled connection lost or reordered bytes"
        );
        drop(flooder);
    });
}

/// Two tasks peeking one stream while its multishot receive waits for data
/// both wait on that request, and both must be woken by the arrival.
#[test]
fn two_tasks_peeking_an_armed_multishot_both_finish() {
    executor(8, 64).run(async {
        let (mut writer, reader) = pair(Preallocated::default()).await;
        let reader = std::rc::Rc::new(reader);
        let peekers: Vec<_> = (0..2)
            .map(|_| {
                let reader = reader.clone();
                crate::spawn_local(async move {
                    let mut p = [0u8; 4];
                    let n = reader.peek(&mut p).await.unwrap();
                    p[..n].to_vec()
                })
            })
            .collect();
        Timer::new(Duration::from_millis(20)).await;
        writer.write_all(b"peek").await.unwrap();
        for peeker in peekers {
            let peeked =
                crate::timer::timeout(Duration::from_secs(1), async { Ok(peeker.await) }).await;
            assert_eq!(
                peeked.ok().as_deref(),
                Some(&b"peek"[..]),
                "a peeker was never woken"
            );
        }
    });
}

/// Draining a multi-buffer bundled arrival in partial steps recycles each
/// completed buffer monotonically while keeping `peek` and `read_uninit`
/// strictly in order.
#[test]
fn direct_drain_partial_bundle_interleaved_with_peek_recycles_bids_monotonically() {
    use std::mem::MaybeUninit;
    executor(16, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(256)).await;
        let payload: Vec<u8> = (0..512usize).map(|i| (i % 251) as u8).collect();
        writer.write_all(&payload).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let initial_held = buffers_held();
        assert!(
            initial_held >= 8,
            "expected at least 8 buffers held for 512 bytes, got {initial_held}"
        );

        let mut prev_held = initial_held;
        let mut collected = Vec::with_capacity(payload.len());
        while collected.len() < payload.len() {
            let mut peek_buf = [0u8; 32];
            let p = reader.peek(&mut peek_buf).await.unwrap();
            assert!(p > 0);
            assert_eq!(
                &peek_buf[..p],
                &payload[collected.len()..collected.len() + p]
            );

            let mut chunk = [MaybeUninit::new(0xAAu8); 70];
            let got = reader.read_uninit(&mut chunk).await.unwrap();
            let n = got.len();
            assert!(n > 0);
            collected.extend_from_slice(got);

            for tail in &chunk[n..] {
                assert_eq!(unsafe { tail.assume_init() }, 0xAA);
            }

            let held = buffers_held();
            assert!(
                held <= prev_held,
                "buffers_held increased from {prev_held} to {held} while draining"
            );
            prev_held = held;
        }
        assert_eq!(collected, payload);
        assert_eq!(buffers_held(), 0);
    });
}

/// Dropping Stream A mid-drain after it has already recycled front buffers of
/// a bundled arrival must NOT double-return those buffers after Stream B has
/// received live data into them.
#[test]
fn drop_mid_drain_after_recycling_does_not_corrupt_another_connection() {
    use std::{mem::MaybeUninit, time::Instant};
    executor(6, 64).run(async {
        let (mut writer_a, mut reader_a) = pair(Preallocated::new(128)).await;

        let msg_a: Vec<u8> = (0..352usize).map(|i| (i % 199) as u8).collect();
        writer_a.write_all(&msg_a).await.unwrap();
        let deadline_a = Instant::now() + Duration::from_secs(2);
        while reader_a.multishot_queue_snapshot().0 < msg_a.len() {
            assert!(
                Instant::now() < deadline_a,
                "timed out waiting for Stream A arrivals"
            );
            Timer::new(Duration::from_millis(5)).await;
        }
        let (queued_a, initial_bids_a, _, _) = reader_a.multishot_queue_snapshot();
        assert_eq!(queued_a, msg_a.len());
        assert_eq!(initial_bids_a.len(), 6, "352 bytes should hold 6 x 64B bids");
        assert_eq!(buffers_held(), 6, "352 bytes should hold 6 x 64B buffers");

        let mut part = [MaybeUninit::<u8>::uninit(); 160];
        let mut taken_a = 0;
        while taken_a < 160 {
            let got = reader_a.read_uninit(&mut part[taken_a..]).await.unwrap();
            assert!(!got.is_empty());
            taken_a += got.len();
        }
        let part_init = unsafe { std::slice::from_raw_parts(part.as_ptr().cast::<u8>(), taken_a) };
        assert_eq!(part_init, &msg_a[..160]);

        let (rem_a, remaining_bids_a, front_returned_a, _) = reader_a.multishot_queue_snapshot();
        assert_eq!(rem_a, msg_a.len() - 160);
        let returned_count = initial_bids_a
            .len()
            .checked_sub(remaining_bids_a.len())
            .expect("remaining bids cannot exceed initial bids");
        assert!(
            returned_count >= 2,
            "first two 64B buffers should have been recycled, got {returned_count}"
        );
        assert_eq!(&initial_bids_a[returned_count..], remaining_bids_a.as_slice());
        if crate::executor().reactor().sys.recv_multi_bundles() {
            assert!(
                front_returned_a >= 2,
                "bundled arrival should have returned_bids >= 2, got {front_returned_a}"
            );
        }
        let returned_a = &initial_bids_a[..returned_count];
        let held_after_partial = buffers_held();
        assert!(
            held_after_partial > 0 && held_after_partial <= 4,
            "first two 64B buffers should have been recycled while the remaining tail stays held, got {held_after_partial}"
        );

        let (mut writer_b, mut reader_b) = pair(Preallocated::new(128)).await;
        let msg_b: Vec<u8> = (0..100usize).map(|i| ((i + 77) % 233) as u8).collect();
        writer_b.write_all(&msg_b).await.unwrap();
        let deadline_b = Instant::now() + Duration::from_secs(2);
        while reader_b.multishot_queue_snapshot().0 < msg_b.len() {
            assert!(
                Instant::now() < deadline_b,
                "timed out waiting for Stream B arrivals: snap_b={:?}, held={}, snap_a={:?}",
                reader_b.multishot_queue_snapshot(),
                buffers_held(),
                reader_a.multishot_queue_snapshot(),
            );
            Timer::new(Duration::from_millis(5)).await;
        }
        let (queued_b, bids_b, _, _) = reader_b.multishot_queue_snapshot();
        assert!(
            queued_b >= msg_b.len(),
            "expected Stream B to queue at least {} bytes, got {queued_b}",
            msg_b.len()
        );
        assert!(
            bids_b.iter().any(|bid| returned_a.contains(bid)),
            "expected Stream B bids ({bids_b:?}) to reuse at least one BID returned by Stream A ({returned_a:?}) before dropping Stream A"
        );

        drop(reader_a);
        Timer::new(Duration::from_millis(10)).await;

        let mut got_b = vec![0u8; msg_b.len()];
        reader_b.read_exact(&mut got_b).await.unwrap();
        assert_eq!(
            got_b, msg_b,
            "Stream B data corrupted when Stream A dropped"
        );
        assert_eq!(buffers_held(), 0);
        drop(writer_a);
        drop(writer_b);
    });
}

/// Zero-copy `AsyncBufRead::fill_buf` / `consume` returns bytes directly from
/// provided buffers, stays sound when held across an `.await` while another
/// stream drains and recycles buffers, clamps oversized `consume`, and
/// interleaves cleanly with `read_uninit` and `peek`.
#[test]
fn zero_copy_fill_buf_consume_interleaved_with_read_uninit_and_peek() {
    use futures_lite::io::AsyncBufReadExt;
    use std::mem::MaybeUninit;
    executor(16, 64).run(async {
        let (mut writer_a, mut reader_a) = pair(Preallocated::new(64)).await;
        let (mut writer_b, mut reader_b) = pair(Preallocated::new(64)).await;

        let msg_a: Vec<u8> = (0..300usize).map(|i| (i % 241) as u8).collect();
        writer_a.write_all(&msg_a).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let slice_a = reader_a.fill_buf().await.unwrap();
        assert!(!slice_a.is_empty());
        let first_len = slice_a.len();
        assert_eq!(slice_a, &msg_a[..first_len]);
        let pool = crate::executor()
            .reactor()
            .sys
            .recv_buffers()
            .expect("provided buffers pool registered");
        assert!(
            pool.borrow().contains_slice(slice_a),
            "fill_buf copied into rx_buf instead of returning a slice from ProvidedBuffers::memory"
        );

        writer_b.write_all(b"other-stream-data").await.unwrap();
        let mut got_b = [0u8; 17];
        reader_b.read_exact(&mut got_b).await.unwrap();
        assert_eq!(&got_b, b"other-stream-data");
        assert_eq!(slice_a, &msg_a[..first_len]);

        let half = first_len / 2;
        reader_a.consume(half);

        let mut peeked = [0u8; 16];
        let p = reader_a.peek(&mut peeked).await.unwrap();
        assert_eq!(&peeked[..p], &msg_a[half..half + p]);

        let mut uninit_chunk = [MaybeUninit::<u8>::uninit(); 32];
        let got = reader_a.read_uninit(&mut uninit_chunk).await.unwrap();
        let rlen = got.len();
        assert_eq!(got, &msg_a[half..half + rlen]);

        let mut pos = half + rlen;
        while pos < msg_a.len() {
            let chunk = reader_a.fill_buf().await.unwrap();
            assert!(!chunk.is_empty());
            let n = chunk.len();
            assert_eq!(chunk, &msg_a[pos..pos + n]);
            reader_a.consume(n);
            pos += n;
        }
        reader_a.consume(9999);
        assert_eq!(buffers_held(), 0);
    });
}

/// Zero-length `read_uninit` returns `Ok(0)` immediately without dropping
/// queued multishot arrivals or marking EOF; real direct-drain EOF sets
/// `rx_done` so subsequent `fill_buf` and `peek` return empty immediately.
#[test]
fn zero_length_read_uninit_and_direct_drain_eof_persistence() {
    use futures_lite::io::AsyncBufReadExt;
    use std::mem::MaybeUninit;
    executor(8, 64).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(128)).await;
        writer.write_all(b"abcdef").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let mut empty: [MaybeUninit<u8>; 0] = [];
        assert_eq!(reader.read_uninit(&mut empty).await.unwrap().len(), 0);

        let mut buf = [MaybeUninit::<u8>::uninit(); 16];
        let got = reader.read_uninit(&mut buf).await.unwrap();
        assert_eq!(got, b"abcdef");

        drop(writer);
        let eof = reader.read_uninit(&mut buf).await.unwrap();
        assert!(eof.is_empty());
        assert_eq!(reader.read_uninit(&mut buf).await.unwrap().len(), 0);
        assert!(reader.fill_buf().await.unwrap().is_empty());
        let mut p = [0u8; 4];
        assert_eq!(reader.peek(&mut p).await.unwrap(), 0);
        assert_eq!(buffers_held(), 0);
    });
}

/// An inline completion waker (`poll_on_wake`) that drains a terminal
/// multishot bundle via `read_uninit` or `fill_buf`/`consume` does not
/// re-enter `socket_ring.borrow_mut()` to re-arm proactively; it returns the
/// queued bytes cleanly and leaves the terminal `rx_multi` source intact so
/// the next normal poll accounts exhaustion and re-arms without leaking
/// buffers.
#[test]
fn inline_waker_draining_terminal_bundle_does_not_reenter_socket_ring() {
    use futures_lite::io::AsyncBufReadExt;
    use std::{
        cell::{Cell, RefCell},
        mem::MaybeUninit,
        rc::Rc,
    };

    executor(1, 64).run(async {
        let (mut writer, reader) = pair(Preallocated::new(256)).await;
        let reader_slot = Rc::new(RefCell::new(Some(reader)));
        let got = Rc::new(RefCell::new(Vec::new()));
        let done = Rc::new(Cell::new(false));

        let r_slot = reader_slot.clone();
        let g = got.clone();
        let d = done.clone();
        crate::test_utils::poll_on_wake(async move {
            let mut reader = r_slot.borrow_mut().take().unwrap();
            let mut buf = [MaybeUninit::<u8>::uninit(); 64];
            let slice = reader.read_uninit(&mut buf).await.unwrap();
            g.borrow_mut().extend_from_slice(slice);
            *r_slot.borrow_mut() = Some(reader);
            d.set(true);
        });
        assert!(!done.get(), "read_uninit should have parked on rx_multi");

        writer.write_all(b"terminal-bundle").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert!(done.get(), "inline waker never completed read_uninit");
        assert_eq!(&*got.borrow(), b"terminal-bundle");

        let mut reader = reader_slot.borrow_mut().take().unwrap();
        writer.write_all(b"after").await.unwrap();
        let mut after = [0u8; 5];
        reader.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"after");
        assert!(reader.multishot_armed());
        assert_eq!(buffers_held(), 0);
        if crate::executor().reactor().sys.recv_multi_bundles() {
            assert!(
                crate::executor()
                    .io_stats()
                    .all_rings()
                    .recv_buffers_exhausted()
                    >= 1
            );
        }
    });

    executor(1, 64).run(async {
        let (mut writer, reader) = pair(Preallocated::new(256)).await;
        let reader_slot = Rc::new(RefCell::new(Some(reader)));
        let got = Rc::new(RefCell::new(Vec::new()));
        let done = Rc::new(Cell::new(false));

        let r_slot = reader_slot.clone();
        let g = got.clone();
        let d = done.clone();
        crate::test_utils::poll_on_wake(async move {
            let mut reader = r_slot.borrow_mut().take().unwrap();
            let slice = reader.fill_buf().await.unwrap();
            let n = slice.len();
            g.borrow_mut().extend_from_slice(slice);
            reader.consume(n);
            *r_slot.borrow_mut() = Some(reader);
            d.set(true);
        });
        assert!(!done.get(), "fill_buf should have parked on rx_multi");

        writer.write_all(b"fill-buf-bundle").await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert!(done.get(), "inline waker never completed fill_buf");
        assert_eq!(&*got.borrow(), b"fill-buf-bundle");

        let mut reader = reader_slot.borrow_mut().take().unwrap();
        writer.write_all(b"more!").await.unwrap();
        let mut after = [0u8; 5];
        reader.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"more!");
        assert!(reader.multishot_armed());
        assert_eq!(buffers_held(), 0);
    });
}

/// Small reads (`buf.len() < rx_buf.buffer_size()`) on a buffered multishot
/// stream stage arrivals into `rx_buf`, releasing provided buffers immediately
/// and preserving exact byte ordering across mixed small and large reads.
#[test]
fn small_reads_stage_into_rx_buf_and_preserve_order_across_mixed_sizes() {
    use futures_lite::io::AsyncBufReadExt;
    use std::mem::MaybeUninit;

    executor(16, 128).run(async {
        let (mut writer, mut reader) = pair(Preallocated::new(512)).await;

        let first_msg: Vec<u8> = (0..132usize).map(|i| (i % 251) as u8).collect();
        writer.write_all(&first_msg).await.unwrap();
        Timer::new(Duration::from_millis(20)).await;
        assert!(
            buffers_held() >= 2,
            "132 bytes should occupy at least two 128B provided buffers before reading"
        );

        let mut hdr = [0u8; 4];
        reader.read_exact(&mut hdr).await.unwrap();
        assert_eq!(&hdr, &first_msg[..4]);
        assert_eq!(
            buffers_held(),
            0,
            "staging the 132B arrival into 512B rx_buf must release all provided buffers immediately"
        );

        let mut body = Vec::with_capacity(128);
        for _ in 0..128 {
            let mut b = [0u8; 1];
            assert_eq!(reader.read(&mut b).await.unwrap(), 1);
            body.push(b[0]);
        }
        assert_eq!(body, first_msg[4..]);

        let mixed: Vec<u8> = (0..1800usize).map(|i| ((i * 7 + 13) % 251) as u8).collect();
        writer.write_all(&mixed).await.unwrap();
        writer.close().await.unwrap();
        Timer::new(Duration::from_millis(20)).await;

        let mut got = Vec::with_capacity(mixed.len());
        let mut small = [0u8; 37];
        reader.read_exact(&mut small).await.unwrap();
        got.extend_from_slice(&small);

        let fill = reader.fill_buf().await.unwrap();
        let take = fill.len().min(100);
        got.extend_from_slice(&fill[..take]);
        reader.consume(take);

        let mut small_uninit = [MaybeUninit::<u8>::uninit(); 64];
        while got.len() < 512 {
            let want = (512 - got.len()).min(small_uninit.len());
            let slice = reader.read_uninit(&mut small_uninit[..want]).await.unwrap();
            assert!(!slice.is_empty());
            got.extend_from_slice(slice);
        }

        let mut large_uninit = [MaybeUninit::<u8>::uninit(); 600];
        let slice = reader.read_uninit(&mut large_uninit).await.unwrap();
        assert!(!slice.is_empty());
        got.extend_from_slice(slice);

        while reader.read_vec(&mut got).await.unwrap() > 0 {}

        assert_eq!(got, mixed);
        assert_eq!(buffers_held(), 0);
    });
}
