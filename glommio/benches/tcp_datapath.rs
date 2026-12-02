//! TCP RX/TX framed data path Criterion benchmarks.
//!
//! Covers four loopback (`127.0.0.1:0`, `TCP_NODELAY = true`) groups:
//!
//! 1. **`small_reads_multishot`**: 64 connections, 132-byte messages over a
//!    `512 x 4 KiB` multishot ring and `Preallocated(8 KiB)` stream buffer,
//!    measuring executor thread CPU time for `132 x read(1 B)`,
//!    `read_exact(4) + read_exact(128)`, and `read(512)` to guard against
//!    small-read regressions on buffered multishot streams.
//! 2. **`rpc_uninit_vs_zerofill`**: 64 connections, 128 B framed replies
//!    (4 B big-endian length + 128 B payload) on `NonBuffered` streams,
//!    measuring executor thread CPU time comparing per-read 64 KiB and
//!    256 KiB spare-capacity zero-fills against a reused 64 KiB control
//!    buffer, `read_uninit`, and `read_vec`.
//! 3. **`framed_tx_vectored`**: two-thread loopback pinned to two distinct
//!    allowed CPUs (falling back to `Placement::Unbound`), measuring wire
//!    throughput for 16 KiB, 128 KiB, and 1 MiB frames across copy-then-send,
//!    prebuilt contiguous `write_all`, manual `write_vectored` loop, and
//!    `write_all_vectored`.
//! 4. **`bulk_rx_multishot`**: two-thread loopback pinned to two distinct
//!    allowed CPUs, measuring 10 MiB framed RX wire throughput with reused
//!    frame buffers (isolating pure RX and copy cost from allocator noise)
//!    across `NonBuffered` (`AsyncRead`, `read_vec`) and `Multishot(512 x 8K)`
//!    with `Preallocated(64 KiB)` (`AsyncRead`, `read_vec`, `AsyncBufRead`
//!    into a reused `Vec`, and in-place `AsyncBufRead` scan).
//!
//! Multishot groups verify provided-buffer multishot execution with a `1 x 64 B`
//! ring probe before registering multishot arms, and each multishot arm
//! verifies on its own executor during setup that a 32-byte loopback
//! `fill_buf()` probe is served zero-copy without invoking `RxBuf::handle_result`,
//! so kernel fallback to plain reads is never mislabeled as multishot.
//!
//! ```bash
//! cargo bench --bench tcp_datapath
//! cargo bench --bench tcp_datapath -- --save-baseline before
//! cargo bench --bench tcp_datapath -- --baseline before
//! ```
//!
//! For reproducible fixed-round instruction counts (e.g. computing
//! `(I(250) - I(50)) / ((250 - 50) * 64)` user instructions per message with
//! startup and warmup cancelled), set `TCP_DATAPATH_FIXED_ROUNDS=<N>` and pass
//! a `small_reads_multishot` arm (`132x_read_1b`, `read_exact_4_plus_128`, or
//! `read_512`):
//!
//! ```bash
//! cargo bench --bench tcp_datapath --no-run
//! BENCH=$(find target/release/deps -maxdepth 1 -type f -executable -name 'tcp_datapath-*' | head -n1)
//! TCP_DATAPATH_FIXED_ROUNDS=50  perf stat -e instructions:u "$BENCH" small_reads_multishot/132x_read_1b
//! TCP_DATAPATH_FIXED_ROUNDS=250 perf stat -e instructions:u "$BENCH" small_reads_multishot/132x_read_1b
//! ```

use std::{
    cell::Cell,
    hint::black_box,
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::{Shutdown, SocketAddr},
    rc::Rc,
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

use criterion::{criterion_group, BenchmarkId, Criterion, Throughput};
use futures_lite::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt};

use glommio::{
    net::{Buffered, Preallocated, RxBuf, TcpListener, TcpStream},
    ExecutorJoinHandle, LocalExecutorBuilder, Placement, RecvBuffers,
};

/// Connection count for single-executor CPU-time groups, amortizing reactor
/// loop and wakeup overhead across concurrent readable sockets.
const SMALL_CONNS: usize = 64;

/// Big-endian framing header length in bytes.
const FRAME_HEADER_LEN: usize = 4;

/// Payload size in bytes for small-read and RPC framed benchmarks.
const SMALL_PAYLOAD_BYTES: usize = 128;

/// Wire size in bytes for one 128 B framed message (4 B header + 128 B body).
const SMALL_WIRE_BYTES: usize = FRAME_HEADER_LEN + SMALL_PAYLOAD_BYTES;

/// First-byte payload sentinel checked on every received frame.
const FRAME_FIRST_BYTE: u8 = 0xA5;

/// Last-byte payload sentinel checked on every received frame.
const FRAME_LAST_BYTE: u8 = 0x5A;

/// Receive buffer size for 64 KiB RPC arms.
const RPC_BUF_64K: usize = 64 * 1024;

/// Receive buffer size for 256 KiB RPC zero-fill arm.
const RPC_BUF_256K: usize = 256 * 1024;

/// Payload sizes evaluated in `framed_tx_vectored`.
const TX_SIZES: &[(&str, usize)] = &[
    ("16KiB", 16 * 1024),
    ("128KiB", 128 * 1024),
    ("1MiB", 1024 * 1024),
];

/// Sink drain buffer size allocated once on the TX sink thread.
const TX_SINK_BUF_BYTES: usize = 256 * 1024;

/// Payload size in bytes for `bulk_rx_multishot` (10 MiB).
const RX_FRAME_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;

/// Wire size in bytes for one 10 MiB frame (4 B header + 10 MiB body).
const RX_FRAME_WIRE_BYTES: usize = FRAME_HEADER_LEN + RX_FRAME_PAYLOAD_BYTES;

/// Multishot ring buffer count for `small_reads_multishot` (`512 x 4 KiB`).
const SMALL_MULTISHOT_COUNT: usize = 512;

/// Multishot ring buffer size for `small_reads_multishot` (`512 x 4 KiB`).
const SMALL_MULTISHOT_BUF_BYTES: usize = 4096;

/// Preallocated stream buffer size for `small_reads_multishot`.
const SMALL_PREALLOC_BYTES: usize = 8192;

/// Multishot ring buffer count for `bulk_rx_multishot` (`512 x 8 KiB`).
const BULK_MULTISHOT_COUNT: usize = 512;

/// Multishot ring buffer size for `bulk_rx_multishot` (`512 x 8 KiB`).
const BULK_MULTISHOT_BUF_BYTES: usize = 8192;

/// Preallocated stream buffer size for `bulk_rx_multishot`.
const BULK_PREALLOC_BYTES: usize = 64 * 1024;

/// Executor placement pair chosen from the process's CPU affinity mask.
#[derive(Clone)]
struct CpuPair {
    /// Placement for server/sender or single-executor groups.
    server: Placement,
    /// Placement for client/receiver in two-thread groups.
    client: Placement,
}

/// Returns the calling thread's CPU time via `CLOCK_THREAD_CPUTIME_ID`.
fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
    }
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Queries the calling thread's allowed CPU IDs via `sched_getaffinity`.
///
/// Sound because `cpu_set_t` is zero-initialized before passing its exact size
/// to `libc::sched_getaffinity(0, ...)`, and `CPU_ISSET` is queried only for
/// indices in `0..libc::CPU_SETSIZE`.
fn allowed_cpus() -> Vec<usize> {
    let mut cpus = Vec::new();
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let rc =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
    if rc == 0 {
        for cpu in 0..libc::CPU_SETSIZE as usize {
            if unsafe { libc::CPU_ISSET(cpu, &set) } {
                cpus.push(cpu);
            }
        }
    }
    cpus
}

/// Picks two distinct CPUs from this process's affinity mask for
/// `Placement::Fixed`, falling back to `Placement::Unbound` when fewer than
/// two allowed CPUs are available.
fn detect_cpu_pair() -> CpuPair {
    let cpus = allowed_cpus();
    if cpus.len() >= 2 {
        CpuPair {
            server: Placement::Fixed(cpus[0]),
            client: Placement::Fixed(cpus[1]),
        }
    } else {
        CpuPair {
            server: Placement::Unbound,
            client: Placement::Unbound,
        }
    }
}

/// Probes once per process whether `io_uring` provided-buffer multishot
/// receives actually run on the active kernel.
///
/// Arms a `1 x 64 B` ring, sends 256 bytes before draining, and verifies that
/// `recv_buffers_exhausted()` becomes non-zero (whereas fallback to plain
/// reads leaves it at zero).
fn multishot_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let Ok(ex) = LocalExecutorBuilder::new(Placement::Unbound)
            .recv_buffers(RecvBuffers::exact(1, 64))
            .make()
        else {
            return false;
        };
        ex.run(async {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind multishot probe");
            let addr = listener.local_addr().unwrap();
            let mut writer = TcpStream::connect(addr)
                .await
                .expect("connect multishot probe");
            let mut reader = listener
                .accept()
                .await
                .expect("accept multishot probe")
                .buffered_with(Preallocated::new(256));
            writer
                .write_all(&[0x42u8; 256])
                .await
                .expect("write multishot probe");
            glommio::timer::sleep(Duration::from_millis(10)).await;
            let mut got = [0u8; 256];
            reader
                .read_exact(&mut got)
                .await
                .expect("read multishot probe");
            glommio::executor()
                .io_stats()
                .all_rings()
                .recv_buffers_exhausted()
                > 0
        })
    })
}

/// Tiny 16-byte `RxBuf` + `Buffered` implementation used during multishot
/// executor setup to verify that `fill_buf()` serves bytes zero-copy from
/// provided buffers without invoking `RxBuf::handle_result`.
struct ProbeRxBuf {
    /// Backing storage if a non-multishot fallback fills this buffer.
    buf: [u8; 16],
    /// Read cursor inside `buf`.
    pos: usize,
    /// Valid byte count inside `buf`.
    cap: usize,
    /// Counts how many times `handle_result` was invoked.
    handle_result_calls: Rc<Cell<usize>>,
}

impl ProbeRxBuf {
    /// Creates a 16-byte probe buffer sharing `handle_result_calls`.
    fn new(handle_result_calls: Rc<Cell<usize>>) -> Self {
        Self {
            buf: [0u8; 16],
            pos: 0,
            cap: 0,
            handle_result_calls,
        }
    }
}

impl RxBuf for ProbeRxBuf {
    fn peek(&self, buf: &mut [u8]) -> usize {
        let avail = self.as_bytes();
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        n
    }

    fn is_empty(&self) -> bool {
        self.pos == self.cap
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[self.pos..self.cap]
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.cap);
        if self.pos == self.cap {
            self.pos = 0;
            self.cap = 0;
        }
    }

    fn buffer_size(&self) -> usize {
        self.buf.len()
    }

    fn handle_result(&mut self, result: usize) {
        self.handle_result_calls
            .set(self.handle_result_calls.get() + 1);
        self.cap += result;
    }

    fn unfilled(&mut self) -> &mut [u8] {
        &mut self.buf[self.cap..]
    }
}

impl Buffered for ProbeRxBuf {}

/// Verifies on the active executor that its provided-buffer ring delivers
/// zero-copy multishot slices on a 32-byte loopback `fill_buf()` probe without
/// calling `RxBuf::handle_result`.
async fn assert_executor_multishot_active() {
    let handle_result_calls = Rc::new(Cell::new(0usize));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind per-executor multishot probe");
    let addr = listener.local_addr().unwrap();
    let mut writer = TcpStream::connect(addr)
        .await
        .expect("connect per-executor multishot probe");
    writer.set_nodelay(true).expect("set probe writer nodelay");
    let server = listener
        .accept()
        .await
        .expect("accept per-executor multishot probe");
    server.set_nodelay(true).expect("set probe reader nodelay");
    let mut reader = server.buffered_with(ProbeRxBuf::new(handle_result_calls.clone()));

    let payload = [0x5Au8; 32];
    writer
        .write_all(&payload)
        .await
        .expect("write per-executor multishot probe");

    let avail = reader
        .fill_buf()
        .await
        .expect("fill_buf per-executor multishot probe");
    assert!(
        !avail.is_empty(),
        "per-executor multishot probe received unexpected EOF"
    );
    assert!(
        avail.iter().all(|&b| b == 0x5A),
        "per-executor multishot probe received unexpected bytes"
    );
    assert_eq!(
        handle_result_calls.get(),
        0,
        "executor did not serve multishot probe zero-copy from provided buffers (handle_result called {} times)",
        handle_result_calls.get()
    );
    let n = avail.len();
    reader.consume(n);
}

/// Builds a framed message with a 4-byte big-endian payload length prefix and
/// first/last sentinel bytes.
fn build_frame(payload_len: usize) -> Vec<u8> {
    let mut frame = vec![0x55u8; FRAME_HEADER_LEN + payload_len];
    let len_u32 = u32::try_from(payload_len).expect("payload fits u32");
    frame[..FRAME_HEADER_LEN].copy_from_slice(&len_u32.to_be_bytes());
    if payload_len > 0 {
        frame[FRAME_HEADER_LEN] = FRAME_FIRST_BYTE;
        frame[FRAME_HEADER_LEN + payload_len - 1] = FRAME_LAST_BYTE;
    }
    frame
}

/// Builds a standalone payload matching [`build_frame`].
fn build_payload(payload_len: usize) -> Vec<u8> {
    let mut payload = vec![0x55u8; payload_len];
    if payload_len > 0 {
        payload[0] = FRAME_FIRST_BYTE;
        payload[payload_len - 1] = FRAME_LAST_BYTE;
    }
    payload
}

/// Reads an 8-byte little-endian batch frame count from `stream`, returning
/// `None` when the peer closes cleanly at a batch boundary.
async fn read_count_or_eof(stream: &mut TcpStream) -> Option<u64> {
    let mut buf = [0u8; 8];
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = stream
            .read(&mut buf[filled..])
            .await
            .expect("read batch count");
        if n == 0 {
            assert_eq!(filled, 0, "truncated batch count on peer close");
            return None;
        }
        filled += n;
    }
    Some(u64::from_le_bytes(buf))
}

/// Read shape exercised by `small_reads_multishot`.
#[derive(Clone, Copy)]
enum SmallReadArm {
    /// 132 consecutive 1-byte `AsyncRead::read` calls per message.
    OneByte,
    /// `read_exact(4)` followed by `read_exact(128)` per message.
    HeaderPlusBody,
    /// Single `read(&mut [0u8; 512])` loop draining each 132-byte message.
    Read512,
}

/// Runs `rounds` measured rounds of 64 concurrent 132-byte messages on one
/// executor with `RecvBuffers::exact(512, 4096)` and `Preallocated(8192)`,
/// returning the executor thread's CPU time spent reading.
fn run_small_reads_multishot(placement: Placement, arm: SmallReadArm, rounds: u64) -> Duration {
    LocalExecutorBuilder::new(placement)
        .recv_buffers(RecvBuffers::exact(
            SMALL_MULTISHOT_COUNT,
            SMALL_MULTISHOT_BUF_BYTES,
        ))
        .spawn(move || async move {
            assert_executor_multishot_active().await;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind small reads listener");
            let addr = listener.local_addr().unwrap();

            let mut writers = Vec::with_capacity(SMALL_CONNS);
            let mut readers = Vec::with_capacity(SMALL_CONNS);
            for _ in 0..SMALL_CONNS {
                let client = TcpStream::connect(addr).await.expect("connect small reads");
                client.set_nodelay(true).expect("set client nodelay");
                let server = listener.accept().await.expect("accept small reads");
                server.set_nodelay(true).expect("set server nodelay");
                writers.push(client);
                readers.push(server.buffered_with(Preallocated::new(SMALL_PREALLOC_BYTES)));
            }

            let msg = build_frame(SMALL_PAYLOAD_BYTES);
            let expected_msg_sum = msg.iter().copied().fold(0u8, u8::wrapping_add);
            let mut cpu = Duration::ZERO;

            for round in 0..rounds + 1 {
                for writer in writers.iter_mut() {
                    writer.write_all(&msg).await.expect("write small msg");
                }

                let start = thread_cpu();
                for reader in readers.iter_mut() {
                    match arm {
                        SmallReadArm::OneByte => {
                            let mut byte = [0u8; 1];
                            let mut acc = 0u8;
                            for _ in 0..SMALL_WIRE_BYTES {
                                let n = reader.read(&mut byte).await.expect("read 1b");
                                assert_eq!(n, 1, "unexpected EOF reading 1B");
                                acc = acc.wrapping_add(byte[0]);
                            }
                            assert_eq!(acc, expected_msg_sum);
                            black_box(acc);
                        }
                        SmallReadArm::HeaderPlusBody => {
                            let mut hdr = [0u8; FRAME_HEADER_LEN];
                            let mut body = [0u8; SMALL_PAYLOAD_BYTES];
                            reader.read_exact(&mut hdr).await.expect("read_exact 4");
                            assert_eq!(u32::from_be_bytes(hdr) as usize, SMALL_PAYLOAD_BYTES);
                            reader.read_exact(&mut body).await.expect("read_exact 128");
                            assert_eq!(body[0], FRAME_FIRST_BYTE);
                            assert_eq!(body[SMALL_PAYLOAD_BYTES - 1], FRAME_LAST_BYTE);
                            black_box((hdr[0], body[SMALL_PAYLOAD_BYTES - 1]));
                        }
                        SmallReadArm::Read512 => {
                            let mut buf = [0u8; 512];
                            let mut got = 0usize;
                            while got < SMALL_WIRE_BYTES {
                                let n = reader.read(&mut buf[got..]).await.expect("read 512");
                                assert!(n > 0, "unexpected EOF in read_512");
                                got += n;
                            }
                            assert_eq!(got, SMALL_WIRE_BYTES);
                            assert_eq!(
                                u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize,
                                SMALL_PAYLOAD_BYTES
                            );
                            assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
                            assert_eq!(buf[SMALL_WIRE_BYTES - 1], FRAME_LAST_BYTE);
                            black_box((got, buf[FRAME_HEADER_LEN], buf[SMALL_WIRE_BYTES - 1]));
                        }
                    }
                }
                if round > 0 {
                    cpu += thread_cpu().saturating_sub(start);
                }
            }

            cpu
        })
        .expect("spawn small reads executor")
        .join()
        .expect("join small reads executor")
}

/// Receive buffer strategy exercised by `rpc_uninit_vs_zerofill`.
#[derive(Clone, Copy)]
enum RpcArm {
    /// Zero-fills 64 KiB spare capacity before every `AsyncRead::read`.
    AsyncReadZeroFill64K,
    /// Zero-fills 256 KiB spare capacity before every `AsyncRead::read`.
    AsyncReadZeroFill256K,
    /// Control: reuses an initialized 64 KiB buffer with no zero-fill.
    AsyncReadReused64K,
    /// Reads into an uninitialized 64 KiB `[MaybeUninit<u8>]` via `read_uninit`.
    ReadUninit64K,
    /// Reads into a reused 64 KiB `Vec<u8>` cleared per reply via `read_vec`.
    ReadVec64K,
}

/// Pre-allocated receive buffer reused across rounds in `rpc_uninit_vs_zerofill`.
enum RpcRxBuf {
    /// Initialized byte buffer for `AsyncRead::read` arms.
    Bytes {
        /// Backing byte storage.
        buf: Vec<u8>,
        /// Whether spare bytes are zero-filled before each `read`.
        zero_fill: bool,
    },
    /// Uninitialized byte storage for `read_uninit`.
    Uninit(Vec<MaybeUninit<u8>>),
    /// Growable `Vec<u8>` cleared before each reply for `read_vec`.
    Vec(Vec<u8>),
}

impl RpcRxBuf {
    /// Allocates the receive buffer for `arm`.
    fn new(arm: RpcArm) -> Self {
        match arm {
            RpcArm::AsyncReadZeroFill64K => Self::Bytes {
                buf: vec![0u8; RPC_BUF_64K],
                zero_fill: true,
            },
            RpcArm::AsyncReadZeroFill256K => Self::Bytes {
                buf: vec![0u8; RPC_BUF_256K],
                zero_fill: true,
            },
            RpcArm::AsyncReadReused64K => Self::Bytes {
                buf: vec![0u8; RPC_BUF_64K],
                zero_fill: false,
            },
            RpcArm::ReadUninit64K => Self::Uninit(vec![MaybeUninit::<u8>::uninit(); RPC_BUF_64K]),
            RpcArm::ReadVec64K => Self::Vec(Vec::with_capacity(RPC_BUF_64K)),
        }
    }
}

/// Reads one 128 B framed reply from `reader` into `rx_buf`, validating the
/// 4-byte length header and first/last payload sentinels.
///
/// The `from_raw_parts` slices in the `Uninit` arm are sound because
/// `read_uninit` initializes `buf[..filled]` before those bytes are inspected.
async fn read_one_rpc_reply(reader: &mut TcpStream, rx_buf: &mut RpcRxBuf) {
    match rx_buf {
        RpcRxBuf::Bytes { buf, zero_fill } => {
            let mut filled = 0usize;
            let mut target_len = FRAME_HEADER_LEN;
            let mut header_parsed = false;

            while filled < target_len {
                if *zero_fill {
                    buf[filled..].fill(0);
                    black_box(buf.as_ptr());
                }
                let n = reader.read(&mut buf[filled..]).await.expect("rpc read");
                assert!(n > 0, "unexpected EOF reading RPC reply");
                filled += n;
                if !header_parsed && filled >= FRAME_HEADER_LEN {
                    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    assert_eq!(len, SMALL_PAYLOAD_BYTES);
                    target_len = FRAME_HEADER_LEN + len;
                    header_parsed = true;
                }
            }

            assert_eq!(filled, SMALL_WIRE_BYTES);
            assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
            assert_eq!(buf[SMALL_WIRE_BYTES - 1], FRAME_LAST_BYTE);
            black_box((buf[FRAME_HEADER_LEN], buf[SMALL_WIRE_BYTES - 1]));
        }
        RpcRxBuf::Uninit(buf) => {
            let mut filled = 0usize;
            let mut target_len = FRAME_HEADER_LEN;
            let mut header_parsed = false;

            while filled < target_len {
                let n = reader
                    .read_uninit(&mut buf[filled..])
                    .await
                    .expect("rpc read_uninit")
                    .len();
                assert!(n > 0, "unexpected EOF reading RPC reply via read_uninit");
                filled += n;
                if !header_parsed && filled >= FRAME_HEADER_LEN {
                    let init =
                        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), filled) };
                    let len = u32::from_be_bytes([init[0], init[1], init[2], init[3]]) as usize;
                    assert_eq!(len, SMALL_PAYLOAD_BYTES);
                    target_len = FRAME_HEADER_LEN + len;
                    header_parsed = true;
                }
            }

            assert_eq!(filled, SMALL_WIRE_BYTES);
            let init = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), filled) };
            assert_eq!(init[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
            assert_eq!(init[SMALL_WIRE_BYTES - 1], FRAME_LAST_BYTE);
            black_box((init[FRAME_HEADER_LEN], init[SMALL_WIRE_BYTES - 1]));
        }
        RpcRxBuf::Vec(buf) => {
            buf.clear();
            let mut target_len = FRAME_HEADER_LEN;
            let mut header_parsed = false;

            while buf.len() < target_len {
                let n = reader.read_vec(buf).await.expect("rpc read_vec");
                assert!(n > 0, "unexpected EOF reading RPC reply via read_vec");
                if !header_parsed && buf.len() >= FRAME_HEADER_LEN {
                    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    assert_eq!(len, SMALL_PAYLOAD_BYTES);
                    target_len = FRAME_HEADER_LEN + len;
                    header_parsed = true;
                }
            }

            assert_eq!(buf.len(), SMALL_WIRE_BYTES);
            assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
            assert_eq!(buf[SMALL_WIRE_BYTES - 1], FRAME_LAST_BYTE);
            black_box((buf[FRAME_HEADER_LEN], buf[SMALL_WIRE_BYTES - 1]));
        }
    }
}

/// Runs `rounds` measured rounds of 64 concurrent 128 B framed replies on one
/// `NonBuffered` executor, returning executor thread CPU time spent reading.
fn run_rpc_uninit_vs_zerofill(placement: Placement, arm: RpcArm, rounds: u64) -> Duration {
    LocalExecutorBuilder::new(placement)
        .spawn(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind rpc listener");
            let addr = listener.local_addr().unwrap();

            let mut writers = Vec::with_capacity(SMALL_CONNS);
            let mut readers = Vec::with_capacity(SMALL_CONNS);
            for _ in 0..SMALL_CONNS {
                let client = TcpStream::connect(addr).await.expect("connect rpc");
                client.set_nodelay(true).expect("set client nodelay");
                let server = listener.accept().await.expect("accept rpc");
                server.set_nodelay(true).expect("set server nodelay");
                writers.push(client);
                readers.push(server);
            }

            let frame = build_frame(SMALL_PAYLOAD_BYTES);
            let mut rx_buf = RpcRxBuf::new(arm);
            let mut cpu = Duration::ZERO;

            for round in 0..rounds + 1 {
                for writer in writers.iter_mut() {
                    writer.write_all(&frame).await.expect("write rpc reply");
                }

                let start = thread_cpu();
                for reader in readers.iter_mut() {
                    read_one_rpc_reply(reader, &mut rx_buf).await;
                }
                if round > 0 {
                    cpu += thread_cpu().saturating_sub(start);
                }
            }

            cpu
        })
        .expect("spawn rpc executor")
        .join()
        .expect("join rpc executor")
}

/// Framed TX write strategy exercised by `framed_tx_vectored`.
#[derive(Clone, Copy)]
enum TxArm {
    /// Copies header + payload into a pre-allocated staging buffer, then calls
    /// `AsyncWrite::write_all`.
    CopyThenSend,
    /// Lower bound: calls `AsyncWrite::write_all` on a prebuilt contiguous
    /// frame.
    Prebuilt,
    /// Manual `AsyncWrite::write_vectored` loop across header + payload slices.
    VectoredLoop,
    /// `TcpStream::write_all_vectored` across header + payload slices.
    AllVectored,
}

/// Writes `header` followed by `payload` via a manual `write_vectored` loop.
async fn write_frame_vectored(
    stream: &mut TcpStream,
    header: &[u8; FRAME_HEADER_LEN],
    payload: &[u8],
) -> io::Result<()> {
    let total = header.len() + payload.len();
    let mut written = 0usize;
    while written < total {
        let n = if written < header.len() {
            let bufs = [IoSlice::new(&header[written..]), IoSlice::new(payload)];
            stream.write_vectored(&bufs).await?
        } else {
            let payload_off = written - header.len();
            let bufs = [IoSlice::new(&payload[payload_off..])];
            stream.write_vectored(&bufs).await?
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero-byte vectored write",
            ));
        }
        written += n;
    }
    Ok(())
}

/// Drains `expected_bytes` from `stream` into the pre-allocated `sink` buffer.
async fn drain_exact_bytes(stream: &mut TcpStream, sink: &mut [u8], expected_bytes: usize) {
    let mut remaining = expected_bytes;
    while remaining > 0 {
        let to_read = remaining.min(sink.len());
        let n = stream.read(&mut sink[..to_read]).await.expect("sink read");
        assert!(n > 0, "unexpected EOF on TX sink");
        remaining -= n;
    }
    black_box(sink[0]);
}

/// Persistent two-thread loopback session driving `framed_tx_vectored` samples
/// over one warmed connection with pre-allocated sender and sink buffers.
struct TxSession {
    /// Sends frame counts for each Criterion sample.
    cmd_tx: Option<mpsc::SyncSender<u64>>,
    /// Receives elapsed wall duration for each sample.
    res_rx: mpsc::Receiver<Duration>,
    /// Sender executor thread handle.
    client: Option<ExecutorJoinHandle<()>>,
    /// Sink executor thread handle.
    server: Option<ExecutorJoinHandle<()>>,
}

impl TxSession {
    /// Spawns pinned sink and sender executors connected over loopback.
    fn start(cpus: &CpuPair, payload_bytes: usize, arm: TxArm) -> Self {
        let wire_bytes = FRAME_HEADER_LEN + payload_bytes;
        let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<u64>(0);
        let (res_tx, res_rx) = mpsc::sync_channel::<Duration>(0);

        let server = LocalExecutorBuilder::new(cpus.server.clone())
            .name("bench-tx-sink")
            .spawn(move || async move {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind tx sink");
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let mut stream = listener.accept().await.expect("accept tx sender");
                stream.set_nodelay(true).expect("set sink nodelay");

                let mut sink = vec![0u8; TX_SINK_BUF_BYTES];
                while let Some(frames) = read_count_or_eof(&mut stream).await {
                    let count = usize::try_from(frames).expect("frames fit usize");
                    stream.write_all(&[0u8]).await.expect("send tx ready ack");
                    drain_exact_bytes(&mut stream, &mut sink, count * wire_bytes).await;
                    stream.write_all(&[1u8]).await.expect("send tx done ack");
                }
            })
            .expect("spawn tx sink");

        let addr = addr_rx.recv().expect("receive tx sink addr");

        let client = LocalExecutorBuilder::new(cpus.client.clone())
            .name("bench-tx-sender")
            .spawn(move || async move {
                let mut stream = TcpStream::connect(addr).await.expect("connect tx sink");
                stream.set_nodelay(true).expect("set sender nodelay");

                let frame = build_frame(payload_bytes);
                let header: [u8; FRAME_HEADER_LEN] =
                    u32::try_from(payload_bytes).unwrap().to_be_bytes();
                let payload = build_payload(payload_bytes);
                let mut staging = vec![0u8; wire_bytes];
                let mut ack = [0u8; 1];

                while let Ok(frames) = cmd_rx.recv() {
                    if frames == 0 {
                        if res_tx.send(Duration::ZERO).is_err() {
                            break;
                        }
                        continue;
                    }
                    stream
                        .write_all(&frames.to_le_bytes())
                        .await
                        .expect("write tx count");
                    stream
                        .read_exact(&mut ack)
                        .await
                        .expect("read tx ready ack");
                    assert_eq!(ack[0], 0);

                    let start = Instant::now();
                    for _ in 0..frames {
                        match arm {
                            TxArm::CopyThenSend => {
                                staging[..FRAME_HEADER_LEN].copy_from_slice(black_box(&header));
                                staging[FRAME_HEADER_LEN..].copy_from_slice(black_box(&payload));
                                stream
                                    .write_all(black_box(&staging))
                                    .await
                                    .expect("write_all copy");
                            }
                            TxArm::Prebuilt => {
                                stream
                                    .write_all(black_box(&frame))
                                    .await
                                    .expect("write_all prebuilt");
                            }
                            TxArm::VectoredLoop => {
                                write_frame_vectored(
                                    &mut stream,
                                    black_box(&header),
                                    black_box(&payload),
                                )
                                .await
                                .expect("write_vectored loop");
                            }
                            TxArm::AllVectored => {
                                let mut bufs = [
                                    IoSlice::new(black_box(&header)),
                                    IoSlice::new(black_box(&payload)),
                                ];
                                stream
                                    .write_all_vectored(&mut bufs)
                                    .await
                                    .expect("write_all_vectored");
                            }
                        }
                    }
                    stream.read_exact(&mut ack).await.expect("read tx done ack");
                    assert_eq!(ack[0], 1);
                    let elapsed = start.elapsed();

                    if res_tx.send(elapsed).is_err() {
                        break;
                    }
                }

                stream.shutdown(Shutdown::Both).await.ok();
            })
            .expect("spawn tx sender");

        Self {
            cmd_tx: Some(cmd_tx),
            res_rx,
            client: Some(client),
            server: Some(server),
        }
    }

    /// Runs one timed batch of `frames` frames and returns its wall duration.
    fn run(&self, frames: u64) -> Duration {
        self.cmd_tx
            .as_ref()
            .expect("tx session active")
            .send(frames)
            .expect("send tx batch");
        self.res_rx.recv().expect("recv tx duration")
    }
}

impl Drop for TxSession {
    fn drop(&mut self) {
        drop(self.cmd_tx.take());
        if let Some(client) = self.client.take() {
            let _ = client.join();
        }
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Receive strategy exercised by `bulk_rx_multishot` (10 MiB frames, reused
/// buffers).
#[derive(Clone, Copy)]
enum RxArm {
    /// `NonBuffered` `AsyncRead::read_exact` into a reused 10 MiB buffer.
    NonBufferedAsyncReadReused,
    /// `NonBuffered` `read_vec` into a reused 10 MiB `Vec` cleared per frame.
    NonBufferedReadVecReused,
    /// `Multishot(512x8K)` + `Preallocated(64K)` `AsyncRead::read_exact` into
    /// a reused 10 MiB buffer.
    MultishotAsyncReadReused,
    /// `Multishot(512x8K)` + `Preallocated(64K)` `read_vec` into a reused
    /// 10 MiB `Vec` cleared per frame.
    MultishotReadVecReused,
    /// `Multishot(512x8K)` + `Preallocated(64K)` `AsyncBufRead` (`fill_buf` +
    /// `extend_from_slice` + `consume`) into a reused 10 MiB `Vec`.
    MultishotAsyncBufReadToReusedVec,
    /// `Multishot(512x8K)` + `Preallocated(64K)` `AsyncBufRead` scanning bytes
    /// in place with no application payload copy.
    MultishotAsyncBufReadScan,
}

impl RxArm {
    /// Whether this arm configures the `512 x 8 KiB` multishot buffer ring.
    fn uses_multishot(self) -> bool {
        matches!(
            self,
            Self::MultishotAsyncReadReused
                | Self::MultishotReadVecReused
                | Self::MultishotAsyncBufReadToReusedVec
                | Self::MultishotAsyncBufReadScan
        )
    }
}

/// Folds every byte in `slice` into a running wrapping `u64` checksum to force
/// an in-place cache-line scan without allocating or copying.
fn checksum_bytes(slice: &[u8]) -> u64 {
    let mut acc = 0u64;
    let (chunks, rem) = slice.as_chunks::<8>();
    for &c in chunks {
        acc = acc.wrapping_add(u64::from_ne_bytes(c));
    }
    for &b in rem {
        acc = acc.wrapping_add(u64::from(b));
    }
    acc
}

/// Reads `count` bytes via `AsyncBufRead` (`fill_buf` / `consume`), appending
/// into `dst`.
async fn buf_read_into_vec(stream: &mut TcpStream<Preallocated>, dst: &mut Vec<u8>, count: usize) {
    let mut remaining = count;
    while remaining > 0 {
        let avail = stream.fill_buf().await.expect("multishot fill_buf");
        assert!(!avail.is_empty(), "unexpected EOF during fill_buf");
        let take = avail.len().min(remaining);
        dst.extend_from_slice(&avail[..take]);
        stream.consume(take);
        remaining -= take;
    }
}

/// Reads `frames` 10 MiB frames via `AsyncRead::read_exact` into a reused
/// payload buffer, capped strictly to each frame boundary.
async fn rx_async_read_reused<S: AsyncRead + Unpin>(
    stream: &mut S,
    hdr: &mut [u8; FRAME_HEADER_LEN],
    frame: &mut [u8],
    frames: u64,
) {
    for _ in 0..frames {
        stream.read_exact(hdr).await.expect("rx read_exact header");
        let frame_len = u32::from_be_bytes(*hdr) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);
        stream
            .read_exact(&mut frame[..frame_len])
            .await
            .expect("rx read_exact body");
        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));
    }
}

/// Reads `frames` 10 MiB frames via `read_vec` into reused `hdr` and `frame`
/// `Vec`s cleared per frame, reading directly into uninitialized spare
/// capacity without reallocation or cross-frame over-read.
async fn rx_read_vec_reused<B: RxBuf>(
    stream: &mut TcpStream<B>,
    hdr: &mut Vec<u8>,
    frame: &mut Vec<u8>,
    frames: u64,
) {
    for _ in 0..frames {
        hdr.clear();
        while hdr.len() < FRAME_HEADER_LEN {
            let n = stream.read_vec(hdr).await.expect("rx read_vec header");
            assert!(n > 0, "unexpected EOF reading read_vec header");
        }
        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        frame.clear();
        while frame.len() < frame_len {
            let n = stream.read_vec(frame).await.expect("rx read_vec body");
            assert!(n > 0, "unexpected EOF reading read_vec body");
        }
        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));
    }
}

/// Reads `frames` 10 MiB frames via `AsyncBufRead` into a reused `Vec`.
async fn rx_buf_read_to_reused_vec(
    stream: &mut TcpStream<Preallocated>,
    hdr: &mut Vec<u8>,
    frame: &mut Vec<u8>,
    frames: u64,
) {
    for _ in 0..frames {
        hdr.clear();
        buf_read_into_vec(stream, hdr, FRAME_HEADER_LEN).await;
        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        frame.clear();
        buf_read_into_vec(stream, frame, frame_len).await;
        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));
    }
}

/// Scans `frames` 10 MiB frames in place via `AsyncBufRead` without copying
/// payload bytes into an application buffer.
async fn rx_buf_read_scan(stream: &mut TcpStream<Preallocated>, hdr: &mut Vec<u8>, frames: u64) {
    for _ in 0..frames {
        hdr.clear();
        buf_read_into_vec(stream, hdr, FRAME_HEADER_LEN).await;
        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        let mut remaining = frame_len;
        let mut first_byte = 0u8;
        let mut last_byte = 0u8;
        let mut checksum = 0u64;

        while remaining > 0 {
            let avail = stream.fill_buf().await.expect("multishot scan fill_buf");
            assert!(!avail.is_empty(), "unexpected EOF during scan fill_buf");
            let take = avail.len().min(remaining);
            let slice = &avail[..take];
            if remaining == frame_len {
                first_byte = slice[0];
            }
            if take == remaining {
                last_byte = slice[take - 1];
            }
            checksum = checksum.wrapping_add(checksum_bytes(slice));
            stream.consume(take);
            remaining -= take;
        }

        assert_eq!(first_byte, FRAME_FIRST_BYTE);
        assert_eq!(last_byte, FRAME_LAST_BYTE);
        black_box(checksum);
    }
}

/// Persistent two-thread loopback session driving `bulk_rx_multishot` samples
/// over one warmed connection with reused frame buffers.
struct RxSession {
    /// Sends frame counts for each Criterion sample.
    cmd_tx: Option<mpsc::SyncSender<u64>>,
    /// Receives elapsed wall duration for each sample.
    res_rx: mpsc::Receiver<Duration>,
    /// Receiver executor thread handle.
    receiver: Option<ExecutorJoinHandle<()>>,
    /// Sender executor thread handle.
    sender: Option<ExecutorJoinHandle<()>>,
}

impl RxSession {
    /// Spawns pinned sender and receiver executors connected over loopback.
    fn start(cpus: &CpuPair, arm: RxArm) -> Self {
        let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<u64>(0);
        let (res_tx, res_rx) = mpsc::sync_channel::<Duration>(0);

        let sender = LocalExecutorBuilder::new(cpus.server.clone())
            .name("bench-rx-sender")
            .spawn(move || async move {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind rx sender");
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                let mut stream = listener.accept().await.expect("accept rx receiver");
                stream.set_nodelay(true).expect("set rx sender nodelay");

                let frame = build_frame(RX_FRAME_PAYLOAD_BYTES);
                while let Some(frames) = read_count_or_eof(&mut stream).await {
                    for _ in 0..frames {
                        stream.write_all(&frame).await.expect("rx sender write_all");
                    }
                }
            })
            .expect("spawn rx sender");

        let addr = addr_rx.recv().expect("receive rx sender addr");

        let mut receiver_builder =
            LocalExecutorBuilder::new(cpus.client.clone()).name("bench-rx-receiver");
        if arm.uses_multishot() {
            receiver_builder = receiver_builder.recv_buffers(RecvBuffers::exact(
                BULK_MULTISHOT_COUNT,
                BULK_MULTISHOT_BUF_BYTES,
            ));
        }

        let receiver = receiver_builder
            .spawn(move || async move {
                if arm.uses_multishot() {
                    assert_executor_multishot_active().await;
                }
                let raw = TcpStream::connect(addr).await.expect("connect rx sender");
                raw.set_nodelay(true).expect("set rx receiver nodelay");

                match arm {
                    RxArm::NonBufferedAsyncReadReused => {
                        let mut stream = raw;
                        let mut hdr = [0u8; FRAME_HEADER_LEN];
                        let mut frame = vec![0u8; RX_FRAME_PAYLOAD_BYTES];
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_async_read_reused(&mut stream, &mut hdr, &mut frame, frames).await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                    RxArm::NonBufferedReadVecReused => {
                        let mut stream = raw;
                        let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
                        assert_eq!(hdr.capacity(), FRAME_HEADER_LEN);
                        let mut frame = Vec::with_capacity(RX_FRAME_PAYLOAD_BYTES);
                        assert_eq!(frame.capacity(), RX_FRAME_PAYLOAD_BYTES);
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_read_vec_reused(&mut stream, &mut hdr, &mut frame, frames).await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                    RxArm::MultishotAsyncReadReused => {
                        let mut stream = raw.buffered_with(Preallocated::new(BULK_PREALLOC_BYTES));
                        let mut hdr = [0u8; FRAME_HEADER_LEN];
                        let mut frame = vec![0u8; RX_FRAME_PAYLOAD_BYTES];
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_async_read_reused(&mut stream, &mut hdr, &mut frame, frames).await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                    RxArm::MultishotReadVecReused => {
                        let mut stream = raw.buffered_with(Preallocated::new(BULK_PREALLOC_BYTES));
                        let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
                        assert_eq!(hdr.capacity(), FRAME_HEADER_LEN);
                        let mut frame = Vec::with_capacity(RX_FRAME_PAYLOAD_BYTES);
                        assert_eq!(frame.capacity(), RX_FRAME_PAYLOAD_BYTES);
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_read_vec_reused(&mut stream, &mut hdr, &mut frame, frames).await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                    RxArm::MultishotAsyncBufReadToReusedVec => {
                        let mut stream = raw.buffered_with(Preallocated::new(BULK_PREALLOC_BYTES));
                        let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
                        let mut frame = Vec::with_capacity(RX_FRAME_PAYLOAD_BYTES);
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_buf_read_to_reused_vec(&mut stream, &mut hdr, &mut frame, frames)
                                .await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                    RxArm::MultishotAsyncBufReadScan => {
                        let mut stream = raw.buffered_with(Preallocated::new(BULK_PREALLOC_BYTES));
                        let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
                        while let Ok(frames) = cmd_rx.recv() {
                            if frames == 0 {
                                if res_tx.send(Duration::ZERO).is_err() {
                                    break;
                                }
                                continue;
                            }
                            let start = Instant::now();
                            stream
                                .write_all(&frames.to_le_bytes())
                                .await
                                .expect("write rx count");
                            rx_buf_read_scan(&mut stream, &mut hdr, frames).await;
                            let elapsed = start.elapsed();
                            if res_tx.send(elapsed).is_err() {
                                break;
                            }
                        }
                        stream.shutdown(Shutdown::Both).await.ok();
                    }
                }
            })
            .expect("spawn rx receiver");

        Self {
            cmd_tx: Some(cmd_tx),
            res_rx,
            receiver: Some(receiver),
            sender: Some(sender),
        }
    }

    /// Runs one timed batch of `frames` 10 MiB frames and returns its wall
    /// duration.
    fn run(&self, frames: u64) -> Duration {
        self.cmd_tx
            .as_ref()
            .expect("rx session active")
            .send(frames)
            .expect("send rx batch");
        self.res_rx.recv().expect("recv rx duration")
    }
}

impl Drop for RxSession {
    fn drop(&mut self) {
        drop(self.cmd_tx.take());
        if let Some(receiver) = self.receiver.take() {
            let _ = receiver.join();
        }
        if let Some(sender) = self.sender.take() {
            let _ = sender.join();
        }
    }
}

/// Registers the `small_reads_multishot` Criterion group.
fn bench_small_reads_multishot(c: &mut Criterion) {
    if !multishot_supported() {
        eprintln!(
            "skipping small_reads_multishot: provided-buffer multishot inactive on this kernel"
        );
        return;
    }

    let cpus = detect_cpu_pair();
    let mut group = c.benchmark_group("small_reads_multishot");
    group
        .sample_size(30)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .throughput(Throughput::Elements(SMALL_CONNS as u64));

    group.bench_function("132x_read_1b", |b| {
        b.iter_custom(|iters| {
            run_small_reads_multishot(cpus.server.clone(), SmallReadArm::OneByte, iters)
        });
    });
    group.bench_function("read_exact_4_plus_128", |b| {
        b.iter_custom(|iters| {
            run_small_reads_multishot(cpus.server.clone(), SmallReadArm::HeaderPlusBody, iters)
        });
    });
    group.bench_function("read_512", |b| {
        b.iter_custom(|iters| {
            run_small_reads_multishot(cpus.server.clone(), SmallReadArm::Read512, iters)
        });
    });
    group.finish();
}

/// Registers the `rpc_uninit_vs_zerofill` Criterion group.
fn bench_rpc_uninit_vs_zerofill(c: &mut Criterion) {
    let cpus = detect_cpu_pair();
    let mut group = c.benchmark_group("rpc_uninit_vs_zerofill");
    group
        .sample_size(30)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .throughput(Throughput::Elements(SMALL_CONNS as u64));

    for &(name, arm) in &[
        ("async_read_zerofill_64k", RpcArm::AsyncReadZeroFill64K),
        ("async_read_zerofill_256k", RpcArm::AsyncReadZeroFill256K),
        ("async_read_reused_64k", RpcArm::AsyncReadReused64K),
        ("read_uninit_64k", RpcArm::ReadUninit64K),
        ("read_vec_64k", RpcArm::ReadVec64K),
    ] {
        group.bench_function(name, |b| {
            b.iter_custom(|iters| run_rpc_uninit_vs_zerofill(cpus.server.clone(), arm, iters));
        });
    }
    group.finish();
}

/// Registers the `framed_tx_vectored` Criterion group.
fn bench_framed_tx_vectored(c: &mut Criterion) {
    let cpus = detect_cpu_pair();
    let mut group = c.benchmark_group("framed_tx_vectored");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));

    for &(size_label, payload_bytes) in TX_SIZES {
        group.throughput(Throughput::Bytes((FRAME_HEADER_LEN + payload_bytes) as u64));
        for &(arm_name, arm) in &[
            ("write_all_copy_then_send", TxArm::CopyThenSend),
            ("write_all_prebuilt", TxArm::Prebuilt),
            ("write_vectored_loop", TxArm::VectoredLoop),
            ("write_all_vectored", TxArm::AllVectored),
        ] {
            group.bench_function(BenchmarkId::new(arm_name, size_label), |b| {
                let session = TxSession::start(&cpus, payload_bytes, arm);
                let _ = session.run(1);
                b.iter_custom(|iters| session.run(iters));
            });
        }
    }
    group.finish();
}

/// Registers the `bulk_rx_multishot` Criterion group.
fn bench_bulk_rx_multishot(c: &mut Criterion) {
    let cpus = detect_cpu_pair();
    let mut group = c.benchmark_group("bulk_rx_multishot");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
        .throughput(Throughput::Bytes(RX_FRAME_WIRE_BYTES as u64));

    for &(name, arm) in &[
        (
            "nonbuffered_async_read_reused",
            RxArm::NonBufferedAsyncReadReused,
        ),
        (
            "nonbuffered_read_vec_reused",
            RxArm::NonBufferedReadVecReused,
        ),
    ] {
        group.bench_function(name, |b| {
            let session = RxSession::start(&cpus, arm);
            let _ = session.run(1);
            b.iter_custom(|iters| session.run(iters));
        });
    }

    if multishot_supported() {
        for &(name, arm) in &[
            (
                "multishot_async_read_reused",
                RxArm::MultishotAsyncReadReused,
            ),
            ("multishot_read_vec_reused", RxArm::MultishotReadVecReused),
            (
                "multishot_async_buf_read_to_reused_vec",
                RxArm::MultishotAsyncBufReadToReusedVec,
            ),
            (
                "multishot_async_buf_read_scan",
                RxArm::MultishotAsyncBufReadScan,
            ),
        ] {
            group.bench_function(name, |b| {
                let session = RxSession::start(&cpus, arm);
                let _ = session.run(1);
                b.iter_custom(|iters| session.run(iters));
            });
        }
    } else {
        eprintln!(
            "skipping bulk_rx_multishot multishot arms: provided-buffer multishot inactive on this kernel"
        );
    }

    group.finish();
}

/// All `small_reads_multishot` arms selectable in fixed-rounds mode.
const SMALL_READ_ARMS: &[(&str, SmallReadArm)] = &[
    ("132x_read_1b", SmallReadArm::OneByte),
    ("read_exact_4_plus_128", SmallReadArm::HeaderPlusBody),
    ("read_512", SmallReadArm::Read512),
];

/// Resolves the `small_reads_multishot` arms to run when
/// `TCP_DATAPATH_FIXED_ROUNDS` is set, ignoring CLI flags such as `--bench`.
fn select_fixed_arms() -> Vec<(&'static str, SmallReadArm)> {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    if filters.is_empty() || filters.iter().any(|f| f == "small_reads_multishot") {
        return SMALL_READ_ARMS.to_vec();
    }
    let mut selected = Vec::new();
    for filter in &filters {
        let matched = SMALL_READ_ARMS.iter().copied().find(|&(name, _)| {
            filter == name || filter == &format!("small_reads_multishot/{name}")
        });
        match matched {
            Some(arm) => selected.push(arm),
            None => panic!(
                "unknown TCP_DATAPATH_FIXED_ROUNDS arm {filter:?}; expected one of \
                 132x_read_1b, read_exact_4_plus_128, read_512 (optionally prefixed with \
                 small_reads_multishot/)"
            ),
        }
    }
    selected
}

/// Runs exactly `rounds` measured rounds of the selected
/// `small_reads_multishot` arm(s) and exits without invoking Criterion,
/// enabling deterministic `perf stat -e instructions:u` deltas.
fn run_fixed_rounds_mode(rounds: u64) {
    let cpus = detect_cpu_pair();
    for (name, arm) in select_fixed_arms() {
        let cpu = run_small_reads_multishot(cpus.server.clone(), arm, rounds);
        println!(
            "small_reads_multishot/{name}: rounds={rounds} messages={} cpu_ms={:.3}",
            rounds * SMALL_CONNS as u64,
            cpu.as_secs_f64() * 1e3
        );
    }
}

criterion_group!(
    benches,
    bench_small_reads_multishot,
    bench_rpc_uninit_vs_zerofill,
    bench_framed_tx_vectored,
    bench_bulk_rx_multishot,
);

fn main() {
    if let Some(raw) = std::env::var_os("TCP_DATAPATH_FIXED_ROUNDS") {
        let rounds: u64 = raw
            .to_str()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .expect("TCP_DATAPATH_FIXED_ROUNDS must be a positive integer");
        run_fixed_rounds_mode(rounds);
        return;
    }
    benches();
    Criterion::default().configure_from_args().final_summary();
}
