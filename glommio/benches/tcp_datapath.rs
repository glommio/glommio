//! TCP RX/TX framed data path microbenchmark.
//!
//! Measures three loopback (`127.0.0.1:0`, `TCP_NODELAY = true`) workloads
//! across two pinned executor cores chosen from the process's allowed CPU
//! affinity mask (falling back to `Placement::Unbound` when fewer than two
//! allowed CPUs are available):
//!
//! 1. **128 B framed RPC ping-pong**: 4-byte big-endian length prefix + 128 B
//!    payload comparing `NonBuffered` `AsyncRead` with per-read 64 KiB /
//!    256 KiB zero-fill (simulating `BytesMut` spare-capacity zeroing) against
//!    small and 64 KiB reused buffers as well as `read_uninit` / `read_vec`.
//! 2. **Framed TX (`16 KiB`, `128 KiB`, `1 MiB`)**: throughput (GiB/s) and
//!    per-frame p50 / p99 latency via `AsyncWrite::write_all` (contiguous
//!    frame), manual `AsyncWrite::write_vectored` (4-byte header + payload),
//!    and `TcpStream::write_all_vectored`.
//! 3. **10 MiB framed RX**: throughput (GiB/s), per-frame p50 / p99 latency,
//!    `VmRSS` / process-wide cumulative `VmHWM`, and `recv_buffers_exhausted`
//!    across `NonBuffered` zero-filled, reused, `read_uninit`, and `read_vec`
//!    variants as well as `Multishot Ring(512x8K)` + `Preallocated(64K)` via
//!    `AsyncRead`, `read_vec`, `AsyncBufRead -> Vec`, and in-place
//!    `AsyncBufRead` scan (no application payload copy; `fill_buf` serves
//!    contiguous arrivals directly from the ring and coalesces short
//!    non-contiguous arrivals into `Preallocated`).
//!
//! Run with:
//! ```bash
//! cargo bench --features bench --bench tcp_datapath
//! cargo bench --features bench --bench tcp_datapath -- --filter pingpong
//! cargo bench --features bench --bench tcp_datapath -- --rounds 3
//! ```

use std::{
    hint::black_box,
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::{Shutdown, SocketAddr},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use futures_lite::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use hdrhistogram::Histogram;

use glommio::{
    net::{Preallocated, TcpListener, TcpStream},
    sync::Semaphore,
    LocalExecutorBuilder, Placement, RecvBuffers,
};

/// Bytes per gibibyte for throughput reporting.
const GIB: f64 = (1024u64 * 1024 * 1024) as f64;

/// Bytes per mebibyte for RSS / HWM reporting.
const KIB_PER_MIB: f64 = 1024.0;

/// Length of the big-endian framing header in bytes.
const FRAME_HEADER_LEN: usize = 4;

/// First-byte payload sentinel checked on every received frame.
const FRAME_FIRST_BYTE: u8 = 0xA5;

/// Last-byte payload sentinel checked on every received frame.
const FRAME_LAST_BYTE: u8 = 0x5A;

/// Payload size in bytes for the framed RPC ping-pong suite.
const RPC_PAYLOAD_BYTES: usize = 128;

/// Wire size in bytes for one RPC frame.
const RPC_WIRE_BYTES: usize = FRAME_HEADER_LEN + RPC_PAYLOAD_BYTES;

/// Warmup RPC round trips before latency recording opens.
const RPC_WARMUP_ITERS: usize = 2_000;

/// Measured RPC round trips per single-connection ping-pong case.
const RPC_MEASURED_ITERS: usize = 50_000;

/// Concurrent connections for the saturated 128 B RPC ping-pong suite.
const RPC_CONCURRENT_CONNS: usize = 16;

/// Warmup RPC round trips per connection in the concurrent RPC suite.
const RPC_CONCURRENT_WARMUP_PER_CONN: usize = 250;

/// Measured RPC round trips per connection in the concurrent RPC suite.
const RPC_CONCURRENT_ITERS_PER_CONN: usize = 5_000;

/// Warmup byte budget per TX case so TCP window autotuning stabilizes.
const TX_WARMUP_BYTES: usize = 128 * 1024 * 1024;

/// Measured byte budget per TX case.
const TX_MEASURED_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Payload size in bytes for the bulk framed RX suite.
const RX_FRAME_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;

/// Wire size in bytes for one 10 MiB frame.
const RX_FRAME_WIRE_BYTES: usize = FRAME_HEADER_LEN + RX_FRAME_PAYLOAD_BYTES;

/// Warmup 10 MiB frames streamed before measurement opens.
const RX_WARMUP_FRAMES: usize = 16;

/// Measured 10 MiB frames per bulk RX case.
const RX_MEASURED_FRAMES: usize = 256;

/// Multishot ring entry count for the 512x8K benchmark configuration.
const MULTISHOT_RING_COUNT: usize = 512;

/// Multishot ring buffer size in bytes for the 512x8K configuration.
const MULTISHOT_RING_BUF_BYTES: usize = 8192;

/// Preallocated stream buffer size in bytes for the multishot cases.
const MULTISHOT_PREALLOC_BYTES: usize = 65_536;

/// Upper histogram bound in nanoseconds (60 seconds).
const HIST_MAX_NS: u64 = 60_000_000_000;

/// CLI configuration parsed from process arguments.
struct CliConfig {
    /// Optional case-insensitive substring filter applied to suite/case names.
    filter: Option<String>,
    /// Number of repeated rounds to run for each matching case.
    rounds: usize,
}

impl CliConfig {
    /// Parses benchmark CLI arguments, ignoring Cargo's `--bench` flag.
    fn from_args() -> Self {
        let mut filter = None;
        let mut rounds = 1usize;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench" => {}
                "--filter" => {
                    filter = args.next().map(|s| s.to_ascii_lowercase());
                }
                "--rounds" => {
                    if let Some(val) = args.next() {
                        rounds = val
                            .parse::<usize>()
                            .expect("--rounds must be a positive integer");
                        assert!(rounds > 0, "--rounds must be >= 1");
                    }
                }
                "--help" | "-h" => {
                    println!(
                        "Usage: tcp_datapath [--filter <substr>] [--rounds <n>]\n\
                         \n\
                         Options:\n\
                           --filter <substr>  Only run cases matching substring (case-insensitive)\n\
                           --rounds <n>       Repeat each suite <n> times (default: 1)"
                    );
                    std::process::exit(0);
                }
                other => {
                    if !other.starts_with('-') && filter.is_none() {
                        filter = Some(other.to_ascii_lowercase());
                    }
                }
            }
        }
        Self { filter, rounds }
    }

    /// Returns whether a case belongs to the active filter (supporting `|`
    /// alternation across case-insensitive substrings).
    fn matches(&self, suite: &str, case: &str) -> bool {
        match &self.filter {
            None => true,
            Some(pat) => {
                let suite_lc = suite.to_ascii_lowercase();
                let case_lc = case.to_ascii_lowercase();
                pat.split('|')
                    .filter(|s| !s.is_empty())
                    .any(|p| suite_lc.contains(p) || case_lc.contains(p))
            }
        }
    }
}

/// Process memory readings sampled from `/proc/self/status`.
///
/// `vm_hwm_kib` (`VmHWM`) is the cumulative high-water mark for the whole
/// benchmark process across all cases run so far; run a single case via
/// `--filter` when comparing per-case peak memory.
#[derive(Debug, Clone, Copy)]
struct ProcMem {
    /// Current resident set size in KiB.
    vm_rss_kib: u64,
    /// Cumulative process-wide peak resident set size (`VmHWM`) in KiB.
    vm_hwm_kib: u64,
}

impl ProcMem {
    /// Reads `VmRSS` and cumulative process-wide `VmHWM` from
    /// `/proc/self/status`.
    fn current() -> Self {
        let content = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let mut vm_rss_kib = 0;
        let mut vm_hwm_kib = 0;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                vm_rss_kib = parse_status_kib(rest);
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                vm_hwm_kib = parse_status_kib(rest);
            }
        }
        Self {
            vm_rss_kib,
            vm_hwm_kib,
        }
    }

    /// Current `VmRSS` in MiB.
    fn rss_mib(self) -> f64 {
        self.vm_rss_kib as f64 / KIB_PER_MIB
    }

    /// Cumulative process-wide `VmHWM` in MiB.
    fn proc_hwm_mib(self) -> f64 {
        self.vm_hwm_kib as f64 / KIB_PER_MIB
    }
}

/// Parses a KiB integer field from a `/proc/self/status` line suffix.
fn parse_status_kib(rest: &str) -> u64 {
    rest.split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Resolved executor placement for server and client threads.
#[derive(Debug, Clone)]
struct CpuPair {
    /// Placement used for the server executor.
    server: Placement,
    /// Placement used for the client executor.
    client: Placement,
    /// Human-readable description of the selected placement.
    summary: String,
    /// Formatted list of CPUs permitted by this process's affinity mask.
    allowed_raw: String,
}

/// Queries the calling thread's allowed CPU IDs from `sched_getaffinity`.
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

/// Formats sorted CPU IDs into compact Linux cpulist notation (e.g. `0-3,8`).
fn format_cpu_list(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return "none".to_string();
    }
    let mut parts = Vec::new();
    let mut start = cpus[0];
    let mut prev = cpus[0];
    for &cpu in &cpus[1..] {
        if cpu == prev + 1 {
            prev = cpu;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = cpu;
            prev = cpu;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(",")
}

/// Detects two distinct CPUs from this process's allowed affinity mask for
/// `Placement::Fixed`, falling back to `Placement::Unbound` when fewer than
/// two allowed CPUs can be determined.
fn detect_cpu_pair() -> CpuPair {
    let cpus = allowed_cpus();
    let allowed_raw = format_cpu_list(&cpus);
    if cpus.len() >= 2 {
        let server_cpu = cpus[0];
        let client_cpu = cpus[1];
        CpuPair {
            server: Placement::Fixed(server_cpu),
            client: Placement::Fixed(client_cpu),
            summary: format!("Fixed(server={server_cpu}, client={client_cpu})"),
            allowed_raw,
        }
    } else {
        CpuPair {
            server: Placement::Unbound,
            client: Placement::Unbound,
            summary: format!("Unbound (only {} allowed CPU(s))", cpus.len()),
            allowed_raw,
        }
    }
}

/// Reads the kernel release string from `/proc/sys/kernel/osrelease`.
fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Reads the first CPU model name reported by `/proc/cpuinfo`.
fn cpu_model() -> String {
    if let Ok(content) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some((_, val)) = rest.split_once(':') {
                    return val.trim().to_string();
                }
            }
        }
    }
    "unknown".to_string()
}

/// Creates a nanosecond latency histogram bounded to 60 seconds.
fn new_ns_histogram() -> Histogram<u64> {
    Histogram::<u64>::new_with_bounds(1, HIST_MAX_NS, 3).expect("valid histogram bounds")
}

/// Records an elapsed duration in nanoseconds, clamped to valid bounds.
fn record_ns(hist: &mut Histogram<u64>, elapsed: Duration) {
    let ns = elapsed.as_nanos().clamp(1, u128::from(HIST_MAX_NS)) as u64;
    hist.record(ns).expect("clamped ns fits histogram");
}

/// Converts a nanosecond histogram quantile into microseconds.
fn quantile_us(hist: &Histogram<u64>, percentile: f64) -> f64 {
    hist.value_at_percentile(percentile) as f64 / 1_000.0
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

/// Builds a framed payload with a 4-byte big-endian length prefix and
/// non-zero sentinel first/last bytes.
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

/// Builds a standalone payload buffer matching [`build_frame`].
fn build_payload(payload_len: usize) -> Vec<u8> {
    let mut payload = vec![0x55u8; payload_len];
    if payload_len > 0 {
        payload[0] = FRAME_FIRST_BYTE;
        payload[payload_len - 1] = FRAME_LAST_BYTE;
    }
    payload
}

/// Client read buffer policy for Suite 1 (128 B RPC ping-pong).
#[derive(Debug, Clone, Copy)]
enum PingPongMode {
    /// Zero-fills a 64 KiB buffer before every `AsyncRead::read`.
    ZeroFill64K,
    /// Zero-fills a 256 KiB buffer before every `AsyncRead::read`.
    ZeroFill256K,
    /// Reuses a small 512 B buffer with no per-read zero-fill.
    Reused512B,
    /// Reuses a 64 KiB buffer with no per-read zero-fill.
    Reused64K,
    /// Reads into an uninitialized 64 KiB `[MaybeUninit<u8>]` via `read_uninit`.
    ReadUninit64K,
    /// Reads into an uninitialized 256 KiB `[MaybeUninit<u8>]` via `read_uninit`.
    ReadUninit256K,
    /// Reads into a 64 KiB `Vec<u8>` spare capacity via `read_vec`.
    ReadVec64K,
}

impl PingPongMode {
    /// Display name printed in the results table.
    fn label(self) -> &'static str {
        match self {
            Self::ZeroFill64K => "NonBuffered + zero-fill 64 KiB",
            Self::ZeroFill256K => "NonBuffered + zero-fill 256 KiB",
            Self::Reused512B => "NonBuffered + reused 512 B (no zero-fill)",
            Self::Reused64K => "NonBuffered + reused 64 KiB (no zero-fill)",
            Self::ReadUninit64K => "NonBuffered + read_uninit (64 KiB)",
            Self::ReadUninit256K => "NonBuffered + read_uninit (256 KiB)",
            Self::ReadVec64K => "NonBuffered + read_vec (64 KiB)",
        }
    }

    /// Receive buffer capacity in bytes for this mode.
    fn buf_size(self) -> usize {
        match self {
            Self::ZeroFill64K | Self::Reused64K | Self::ReadUninit64K | Self::ReadVec64K => {
                64 * 1024
            }
            Self::ZeroFill256K | Self::ReadUninit256K => 256 * 1024,
            Self::Reused512B => 512,
        }
    }

    /// Whether the spare region is zero-filled before each `read`.
    fn zero_fill(self) -> bool {
        matches!(self, Self::ZeroFill64K | Self::ZeroFill256K)
    }
}

/// Outcome of one Suite 1 RPC ping-pong case.
struct PingPongResult {
    /// Human-readable case label.
    label: &'static str,
    /// Median RTT in microseconds.
    p50_us: f64,
    /// 99th-percentile RTT in microseconds.
    p99_us: f64,
    /// 99.9th-percentile RTT in microseconds.
    p999_us: f64,
    /// Arithmetic mean RTT in microseconds.
    mean_us: f64,
    /// Client executor thread CPU time per RPC in microseconds.
    cpu_us: f64,
    /// Sustained requests per second across the measured loop.
    rps: f64,
    /// Process memory sampled while executors and streams are live.
    mem: ProcMem,
}

/// Pre-allocated per-connection receive buffer reused across warmup and
/// measured RPC iterations.
enum RpcClientBuf {
    /// Initialized receive buffer for `AsyncRead::read` modes.
    Bytes(Vec<u8>),
    /// Uninitialized receive buffer for `read_uninit` modes.
    Uninit(Vec<MaybeUninit<u8>>),
    /// Growable receive buffer for `read_vec` mode.
    Vec(Vec<u8>),
}

impl RpcClientBuf {
    /// Allocates the receive buffer appropriate for `mode`.
    fn new(mode: PingPongMode) -> Self {
        match mode {
            PingPongMode::ZeroFill64K
            | PingPongMode::ZeroFill256K
            | PingPongMode::Reused512B
            | PingPongMode::Reused64K => Self::Bytes(vec![0u8; mode.buf_size()]),
            PingPongMode::ReadUninit64K | PingPongMode::ReadUninit256K => {
                Self::Uninit(vec![MaybeUninit::<u8>::uninit(); mode.buf_size()])
            }
            PingPongMode::ReadVec64K => Self::Vec(Vec::with_capacity(mode.buf_size())),
        }
    }
}

/// Runs `iters` 128 B framed RPC round trips on `stream` using pre-allocated
/// `req` and `rx_buf`, optionally recording each round-trip latency into
/// `hist`.
///
/// The `from_raw_parts` slices in the `ReadUninit*` branch are sound because
/// `read_uninit` initializes `rx_buf[..filled]` before those bytes are read.
async fn run_rpc_iters(
    stream: &mut TcpStream,
    mode: PingPongMode,
    req: &[u8],
    rx_buf: &mut RpcClientBuf,
    iters: usize,
    mut hist: Option<&mut Histogram<u64>>,
) {
    match rx_buf {
        RpcClientBuf::Bytes(rx_buf) => {
            let zero_fill = mode.zero_fill();
            for _ in 0..iters {
                let iter_start = Instant::now();
                stream.write_all(req).await.expect("client write rpc");

                let mut filled = 0usize;
                let mut target_len = FRAME_HEADER_LEN;
                let mut header_parsed = false;

                while filled < target_len {
                    if zero_fill {
                        rx_buf[filled..].fill(0);
                        black_box(rx_buf.as_ptr());
                    }
                    let n = stream
                        .read(&mut rx_buf[filled..])
                        .await
                        .expect("client read rpc");
                    assert!(n > 0, "unexpected EOF during RPC ping-pong");
                    filled += n;
                    if !header_parsed && filled >= FRAME_HEADER_LEN {
                        let len = u32::from_be_bytes([rx_buf[0], rx_buf[1], rx_buf[2], rx_buf[3]])
                            as usize;
                        assert_eq!(len, RPC_PAYLOAD_BYTES);
                        target_len = FRAME_HEADER_LEN + len;
                        header_parsed = true;
                    }
                }

                assert_eq!(filled, RPC_WIRE_BYTES);
                assert_eq!(rx_buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
                assert_eq!(rx_buf[RPC_WIRE_BYTES - 1], FRAME_LAST_BYTE);
                black_box((rx_buf[FRAME_HEADER_LEN], rx_buf[RPC_WIRE_BYTES - 1]));

                if let Some(h) = hist.as_deref_mut() {
                    record_ns(h, iter_start.elapsed());
                }
            }
        }
        RpcClientBuf::Uninit(rx_buf) => {
            for _ in 0..iters {
                let iter_start = Instant::now();
                stream.write_all(req).await.expect("client write rpc");

                let mut filled = 0usize;
                let mut target_len = FRAME_HEADER_LEN;
                let mut header_parsed = false;

                while filled < target_len {
                    let got = stream
                        .read_uninit(&mut rx_buf[filled..])
                        .await
                        .expect("client read_uninit rpc");
                    let n = got.len();
                    assert!(n > 0, "unexpected EOF during RPC read_uninit");
                    filled += n;
                    if !header_parsed && filled >= FRAME_HEADER_LEN {
                        let init = unsafe {
                            std::slice::from_raw_parts(rx_buf.as_ptr().cast::<u8>(), filled)
                        };
                        let len = u32::from_be_bytes([init[0], init[1], init[2], init[3]]) as usize;
                        assert_eq!(len, RPC_PAYLOAD_BYTES);
                        target_len = FRAME_HEADER_LEN + len;
                        header_parsed = true;
                    }
                }

                assert_eq!(filled, RPC_WIRE_BYTES);
                let init =
                    unsafe { std::slice::from_raw_parts(rx_buf.as_ptr().cast::<u8>(), filled) };
                assert_eq!(init[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
                assert_eq!(init[RPC_WIRE_BYTES - 1], FRAME_LAST_BYTE);
                black_box((init[FRAME_HEADER_LEN], init[RPC_WIRE_BYTES - 1]));

                if let Some(h) = hist.as_deref_mut() {
                    record_ns(h, iter_start.elapsed());
                }
            }
        }
        RpcClientBuf::Vec(rx_buf) => {
            for _ in 0..iters {
                let iter_start = Instant::now();
                stream.write_all(req).await.expect("client write rpc");

                rx_buf.clear();
                let mut target_len = FRAME_HEADER_LEN;
                let mut header_parsed = false;

                while rx_buf.len() < target_len {
                    let n = stream.read_vec(rx_buf).await.expect("client read_vec rpc");
                    assert!(n > 0, "unexpected EOF during RPC read_vec");
                    if !header_parsed && rx_buf.len() >= FRAME_HEADER_LEN {
                        let len = u32::from_be_bytes([rx_buf[0], rx_buf[1], rx_buf[2], rx_buf[3]])
                            as usize;
                        assert_eq!(len, RPC_PAYLOAD_BYTES);
                        target_len = FRAME_HEADER_LEN + len;
                        header_parsed = true;
                    }
                }

                assert_eq!(rx_buf.len(), RPC_WIRE_BYTES);
                assert_eq!(rx_buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
                assert_eq!(rx_buf[RPC_WIRE_BYTES - 1], FRAME_LAST_BYTE);
                black_box((rx_buf[FRAME_HEADER_LEN], rx_buf[RPC_WIRE_BYTES - 1]));

                if let Some(h) = hist.as_deref_mut() {
                    record_ns(h, iter_start.elapsed());
                }
            }
        }
    }
}

/// Runs one single-connection 128 B framed RPC ping-pong case across pinned
/// server and client cores.
fn run_ping_pong_case(cpus: &CpuPair, mode: PingPongMode) -> PingPongResult {
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    let total_iters = RPC_WARMUP_ITERS + RPC_MEASURED_ITERS;

    let server = LocalExecutorBuilder::new(cpus.server.clone())
        .name("bench-rpc-server")
        .spawn(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind rpc listener");
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let mut stream = listener.accept().await.expect("accept rpc client");
            stream.set_nodelay(true).expect("set server nodelay");

            let mut buf = [0u8; RPC_WIRE_BYTES];
            for _ in 0..total_iters {
                stream.read_exact(&mut buf).await.expect("server read rpc");
                stream.write_all(&buf).await.expect("server write rpc");
            }
        })
        .expect("spawn rpc server");

    let addr = addr_rx.recv().expect("receive server addr");

    let client = LocalExecutorBuilder::new(cpus.client.clone())
        .name("bench-rpc-client")
        .spawn(move || async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect rpc server");
            stream.set_nodelay(true).expect("set client nodelay");

            let req = build_frame(RPC_PAYLOAD_BYTES);
            let mut rx_buf = RpcClientBuf::new(mode);
            let mut hist = new_ns_histogram();

            run_rpc_iters(&mut stream, mode, &req, &mut rx_buf, RPC_WARMUP_ITERS, None).await;

            let bench_start = Instant::now();
            let cpu_start = thread_cpu();
            run_rpc_iters(
                &mut stream,
                mode,
                &req,
                &mut rx_buf,
                RPC_MEASURED_ITERS,
                Some(&mut hist),
            )
            .await;
            let total_elapsed = bench_start.elapsed();
            let cpu_elapsed = thread_cpu().saturating_sub(cpu_start);

            let mem = ProcMem::current();
            stream.shutdown(Shutdown::Both).await.ok();

            PingPongResult {
                label: mode.label(),
                p50_us: quantile_us(&hist, 50.0),
                p99_us: quantile_us(&hist, 99.0),
                p999_us: quantile_us(&hist, 99.9),
                mean_us: hist.mean() / 1_000.0,
                cpu_us: cpu_elapsed.as_secs_f64() * 1_000_000.0 / RPC_MEASURED_ITERS as f64,
                rps: RPC_MEASURED_ITERS as f64 / total_elapsed.as_secs_f64(),
                mem,
            }
        })
        .expect("spawn rpc client");

    let res = client.join().expect("join rpc client");
    server.join().expect("join rpc server");
    res
}

/// Runs a 16-connection concurrent 128 B framed RPC ping-pong case so both
/// cores stay saturated and per-read zero-fill cannot hide behind idle sleep.
///
/// All tasks, buffers, and per-task histograms are allocated before timing
/// opens, reused seamlessly from warmup into measurement, and histograms are
/// merged only after stopping the wall and CPU clocks.
fn run_concurrent_ping_pong_case(cpus: &CpuPair, mode: PingPongMode) -> PingPongResult {
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();
    let per_conn_total = RPC_CONCURRENT_WARMUP_PER_CONN + RPC_CONCURRENT_ITERS_PER_CONN;
    let total_measured = RPC_CONCURRENT_CONNS * RPC_CONCURRENT_ITERS_PER_CONN;

    let server = LocalExecutorBuilder::new(cpus.server.clone())
        .name("bench-rpc16-server")
        .spawn(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind rpc16 listener");
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let mut tasks = Vec::with_capacity(RPC_CONCURRENT_CONNS);
            for _ in 0..RPC_CONCURRENT_CONNS {
                let mut stream = listener.accept().await.expect("accept rpc16 client");
                stream.set_nodelay(true).expect("set server16 nodelay");
                tasks.push(glommio::spawn_local(async move {
                    let mut buf = [0u8; RPC_WIRE_BYTES];
                    for _ in 0..per_conn_total {
                        stream.read_exact(&mut buf).await.expect("server16 read");
                        stream.write_all(&buf).await.expect("server16 write");
                    }
                }));
            }
            for task in tasks {
                task.await;
            }
        })
        .expect("spawn rpc16 server");

    let addr = addr_rx.recv().expect("receive rpc16 server addr");

    let client = LocalExecutorBuilder::new(cpus.client.clone())
        .name("bench-rpc16-client")
        .spawn(move || async move {
            let mut streams = Vec::with_capacity(RPC_CONCURRENT_CONNS);
            for _ in 0..RPC_CONCURRENT_CONNS {
                let stream = TcpStream::connect(addr).await.expect("connect rpc16");
                stream.set_nodelay(true).expect("set client16 nodelay");
                streams.push(stream);
            }

            let warmed = Rc::new(Semaphore::new(0));
            let go = Rc::new(Semaphore::new(0));
            let mut tasks = Vec::with_capacity(RPC_CONCURRENT_CONNS);
            for mut stream in streams {
                let req = build_frame(RPC_PAYLOAD_BYTES);
                let mut rx_buf = RpcClientBuf::new(mode);
                let mut local_hist = new_ns_histogram();
                let warmed_ref = warmed.clone();
                let go_ref = go.clone();
                tasks.push(glommio::spawn_local(async move {
                    run_rpc_iters(
                        &mut stream,
                        mode,
                        &req,
                        &mut rx_buf,
                        RPC_CONCURRENT_WARMUP_PER_CONN,
                        None,
                    )
                    .await;
                    warmed_ref.signal(1);
                    go_ref.acquire(1).await.expect("acquire rpc16 start gate");
                    run_rpc_iters(
                        &mut stream,
                        mode,
                        &req,
                        &mut rx_buf,
                        RPC_CONCURRENT_ITERS_PER_CONN,
                        Some(&mut local_hist),
                    )
                    .await;
                    (stream, local_hist)
                }));
            }

            warmed
                .acquire(RPC_CONCURRENT_CONNS as u64)
                .await
                .expect("wait for rpc16 warmup");

            let bench_start = Instant::now();
            let cpu_start = thread_cpu();
            go.signal(RPC_CONCURRENT_CONNS as u64);

            let mut outputs = Vec::with_capacity(RPC_CONCURRENT_CONNS);
            for task in tasks {
                outputs.push(task.await);
            }

            let total_elapsed = bench_start.elapsed();
            let cpu_elapsed = thread_cpu().saturating_sub(cpu_start);

            let mut merged = new_ns_histogram();
            let mut live_streams = Vec::with_capacity(RPC_CONCURRENT_CONNS);
            for (stream, local_hist) in outputs {
                merged.add(&local_hist).expect("merge rpc16 histograms");
                live_streams.push(stream);
            }

            let mem = ProcMem::current();
            for stream in live_streams {
                stream.shutdown(Shutdown::Both).await.ok();
            }

            PingPongResult {
                label: mode.label(),
                p50_us: quantile_us(&merged, 50.0),
                p99_us: quantile_us(&merged, 99.0),
                p999_us: quantile_us(&merged, 99.9),
                mean_us: merged.mean() / 1_000.0,
                cpu_us: cpu_elapsed.as_secs_f64() * 1_000_000.0 / total_measured as f64,
                rps: total_measured as f64 / total_elapsed.as_secs_f64(),
                mem,
            }
        })
        .expect("spawn rpc16 client");

    let res = client.join().expect("join rpc16 client");
    server.join().expect("join rpc16 server");
    res
}

/// Write method used in Suite 2 (framed TX).
#[derive(Debug, Clone, Copy)]
enum TxMode {
    /// Single contiguous `[4B hdr | payload]` buffer via `write_all`.
    Contiguous,
    /// Split 4-byte header + payload via manual `write_vectored` loop.
    ManualVectored,
    /// Split 4-byte header + payload via `TcpStream::write_all_vectored`.
    AllVectored,
}

impl TxMode {
    /// Display name for the TX write method.
    fn label(self) -> &'static str {
        match self {
            Self::Contiguous => "write_all (contiguous)",
            Self::ManualVectored => "write_vectored (hdr+body)",
            Self::AllVectored => "write_all_vectored (hdr+body)",
        }
    }
}

/// Outcome of one Suite 2 framed TX case.
struct TxResult {
    /// Display label combining payload size and write method.
    label: String,
    /// Aggregate wire throughput in GiB/s.
    gib_per_sec: f64,
    /// Median per-frame write completion latency in microseconds.
    p50_us: f64,
    /// 99th-percentile per-frame write completion latency in microseconds.
    p99_us: f64,
    /// Sender executor thread CPU time per frame in microseconds.
    cpu_us: f64,
    /// Process memory sampled while executors and streams are live.
    mem: ProcMem,
}

/// Writes a 4-byte header and payload using `AsyncWrite::write_vectored`,
/// looping until the full frame is sent across any short write boundary.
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

/// Formats a payload byte count as a compact human-readable label.
fn format_size_label(bytes: usize) -> String {
    if bytes >= 1024 * 1024 && bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", bytes / (1024 * 1024))
    } else if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// Drains `expected_bytes` from `stream` into the caller-provided `sink`
/// buffer.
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

/// Runs one framed TX case at `payload_bytes` using `mode`.
fn run_tx_case(cpus: &CpuPair, payload_bytes: usize, mode: TxMode) -> TxResult {
    let wire_bytes = FRAME_HEADER_LEN + payload_bytes;
    let warmup_frames = (TX_WARMUP_BYTES / payload_bytes).max(16);
    let measured_frames = (TX_MEASURED_BYTES / payload_bytes).max(256);
    let warmup_wire_bytes = warmup_frames * wire_bytes;
    let measured_wire_bytes = measured_frames * wire_bytes;

    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server = LocalExecutorBuilder::new(cpus.server.clone())
        .name("bench-tx-sink")
        .spawn(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind tx sink");
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let mut stream = listener.accept().await.expect("accept tx sender");
            stream.set_nodelay(true).expect("set sink nodelay");

            let mut sink = vec![0u8; 256 * 1024];
            drain_exact_bytes(&mut stream, &mut sink, warmup_wire_bytes).await;
            stream.write_all(&[1u8]).await.expect("send warmup ack");

            drain_exact_bytes(&mut stream, &mut sink, measured_wire_bytes).await;
            stream.write_all(&[2u8]).await.expect("send final ack");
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
                (u32::try_from(payload_bytes).unwrap()).to_be_bytes();
            let payload = build_payload(payload_bytes);

            for _ in 0..warmup_frames {
                match mode {
                    TxMode::Contiguous => stream.write_all(&frame).await.expect("warmup write_all"),
                    TxMode::ManualVectored => write_frame_vectored(&mut stream, &header, &payload)
                        .await
                        .expect("warmup write_vectored"),
                    TxMode::AllVectored => {
                        let mut bufs = [IoSlice::new(&header), IoSlice::new(&payload)];
                        stream
                            .write_all_vectored(&mut bufs)
                            .await
                            .expect("warmup write_all_vectored");
                    }
                }
            }

            let mut ack = [0u8; 1];
            stream.read_exact(&mut ack).await.expect("read warmup ack");
            assert_eq!(ack[0], 1);

            let mut hist = new_ns_histogram();
            let total_start = Instant::now();
            let cpu_start = thread_cpu();

            for _ in 0..measured_frames {
                let frame_start = Instant::now();
                match mode {
                    TxMode::Contiguous => stream.write_all(&frame).await.expect("write_all"),
                    TxMode::ManualVectored => write_frame_vectored(&mut stream, &header, &payload)
                        .await
                        .expect("write_vectored"),
                    TxMode::AllVectored => {
                        let mut bufs = [IoSlice::new(&header), IoSlice::new(&payload)];
                        stream
                            .write_all_vectored(&mut bufs)
                            .await
                            .expect("write_all_vectored");
                    }
                }
                record_ns(&mut hist, frame_start.elapsed());
            }

            stream.read_exact(&mut ack).await.expect("read final ack");
            assert_eq!(ack[0], 2);

            let total_elapsed = total_start.elapsed();
            let cpu_elapsed = thread_cpu().saturating_sub(cpu_start);
            let mem = ProcMem::current();
            stream.shutdown(Shutdown::Both).await.ok();

            let label = format!("{} {}", format_size_label(payload_bytes), mode.label());
            TxResult {
                label,
                gib_per_sec: (measured_wire_bytes as f64 / GIB) / total_elapsed.as_secs_f64(),
                p50_us: quantile_us(&hist, 50.0),
                p99_us: quantile_us(&hist, 99.0),
                cpu_us: cpu_elapsed.as_secs_f64() * 1_000_000.0 / measured_frames as f64,
                mem,
            }
        })
        .expect("spawn tx sender");

    let res = client.join().expect("join tx sender");
    server.join().expect("join tx sink");
    res
}

/// Receive strategy evaluated in Suite 3 (10 MiB framed RX).
#[derive(Debug, Clone, Copy)]
enum RxMode {
    /// `NonBuffered` reading directly into a fresh `Vec<u8>` per frame while
    /// zero-filling `chunk` spare bytes before every `read` (`BytesMut` model).
    NonBufferedDirectZeroFill(usize),
    /// `NonBuffered` reading into a zero-filled `chunk` scratch buffer and
    /// copying into a fresh `Vec<u8>` per frame.
    NonBufferedScratchZeroFill(usize),
    /// `NonBuffered` reading into a reused `chunk` scratch buffer (no
    /// zero-fill) and copying into a fresh `Vec<u8>` per frame.
    NonBufferedScratchReused(usize),
    /// `NonBuffered` reading directly into a reused frame buffer in `chunk`
    /// slices with no zero-fill and no extra copy (`recv_uninit` lower bound).
    NonBufferedDirectReused(usize),
    /// `NonBuffered` reading directly into a fresh `Vec<u8>` spare capacity in
    /// `chunk`-sized `read_uninit` slices with zero zero-fill.
    NonBufferedReadUninitChunked(usize),
    /// `NonBuffered` reading directly into a fresh `Vec<u8>` via `read_vec`
    /// (full uninitialized spare capacity, zero `unsafe`).
    NonBufferedReadVecFreshVec,
    /// `Multishot Ring(512x8K)` + `Preallocated(64K)` using `read_vec` directly
    /// into a fresh `Vec<u8>` per frame (direct-drain, zero zero-fill).
    MultishotReadVecFreshVec,
    /// `Multishot Ring(512x8K)` + `Preallocated(64K)` using `AsyncRead` into a
    /// fresh zero-initialized `Vec<u8>` per frame (`read_exact`).
    MultishotAsyncReadFreshVec,
    /// `Multishot Ring(512x8K)` + `Preallocated(64K)` using `AsyncRead` into a
    /// reused `Vec<u8>` (`read_exact`, isolating pure multishot copy cost).
    MultishotAsyncReadReusedVec,
    /// `Multishot Ring(512x8K)` + `Preallocated(64K)` using `AsyncBufRead`
    /// (`fill_buf` / `consume`) copying into a fresh `Vec<u8>` per frame.
    MultishotAsyncBufReadFreshVec,
    /// `Multishot Ring(512x8K)` + `Preallocated(64K)` using `AsyncBufRead`
    /// (`fill_buf` / `consume`) scanning bytes in place without an application
    /// payload copy.
    MultishotAsyncBufReadScan,
}

impl RxMode {
    /// Human-readable label shown in the Suite 3 table, relabeled clearly if
    /// multishot fell back to plain reads on the active kernel.
    fn label(self, multishot_active: bool) -> String {
        let raw = match self {
            Self::NonBufferedDirectZeroFill(sz) => {
                format!(
                    "NonBuffered + direct zero-fill {} (fresh Vec)",
                    format_size_label(sz)
                )
            }
            Self::NonBufferedScratchZeroFill(sz) => {
                format!(
                    "NonBuffered + scratch zero-fill {} -> Vec",
                    format_size_label(sz)
                )
            }
            Self::NonBufferedScratchReused(sz) => {
                format!(
                    "NonBuffered + scratch reused {} -> Vec",
                    format_size_label(sz)
                )
            }
            Self::NonBufferedDirectReused(sz) => {
                format!(
                    "NonBuffered + direct reused {} (lower bound)",
                    format_size_label(sz)
                )
            }
            Self::NonBufferedReadUninitChunked(sz) => {
                format!(
                    "NonBuffered + read_uninit {} (fresh Vec)",
                    format_size_label(sz)
                )
            }
            Self::NonBufferedReadVecFreshVec => "NonBuffered + read_vec (fresh Vec)".to_string(),
            Self::MultishotReadVecFreshVec => {
                "Multishot(512x8K) + Prealloc(64K) read_vec (fresh Vec)".to_string()
            }
            Self::MultishotAsyncReadFreshVec => {
                "Multishot(512x8K) + Prealloc(64K) AsyncRead (fresh Vec)".to_string()
            }
            Self::MultishotAsyncReadReusedVec => {
                "Multishot(512x8K) + Prealloc(64K) AsyncRead (reused Vec)".to_string()
            }
            Self::MultishotAsyncBufReadFreshVec => {
                "Multishot(512x8K) + Prealloc(64K) AsyncBufRead -> Vec".to_string()
            }
            Self::MultishotAsyncBufReadScan => {
                "Multishot(512x8K) + Prealloc(64K) AsyncBufRead scan".to_string()
            }
        };
        if self.uses_multishot() && !multishot_active {
            raw.replacen("Multishot(512x8K)", "Fallback(no multishot)", 1)
        } else {
            raw
        }
    }

    /// Whether this mode enables the 512x8K multishot receive buffer ring.
    fn uses_multishot(self) -> bool {
        matches!(
            self,
            Self::MultishotReadVecFreshVec
                | Self::MultishotAsyncReadFreshVec
                | Self::MultishotAsyncReadReusedVec
                | Self::MultishotAsyncBufReadFreshVec
                | Self::MultishotAsyncBufReadScan
        )
    }
}

/// Outcome of one Suite 3 bulk 10 MiB framed RX case.
struct RxResult {
    /// Human-readable case label.
    label: String,
    /// Aggregate wire throughput in GiB/s.
    gib_per_sec: f64,
    /// Median per-10MiB-frame latency in microseconds.
    p50_us: f64,
    /// 99th-percentile per-10MiB-frame latency in microseconds.
    p99_us: f64,
    /// Receiver executor thread CPU time per 10 MiB frame in microseconds.
    cpu_us: f64,
    /// Process memory sampled while the receiver stream and ring are live.
    mem: ProcMem,
    /// Count of `recv_buffers_exhausted` reported by `io_stats()` during the
    /// measured window.
    recv_buffers_exhausted: u64,
}

/// Reads 10 MiB frames on a `NonBuffered` stream directly into a fresh `Vec`,
/// zero-filling up to `chunk` spare bytes before every `read` to model
/// `BytesMut` spare-capacity zeroing. Reads are capped at the remaining bytes
/// of the current header or frame so warmup never carries bytes across the
/// measurement boundary.
async fn rx_nonbuffered_direct_zero_fill(
    stream: &mut TcpStream,
    chunk: usize,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN);

        while buf.len() < FRAME_HEADER_LEN {
            let old = buf.len();
            let to_read = (FRAME_HEADER_LEN - old).min(chunk);
            buf.resize(old + to_read, 0);
            black_box(buf.as_ptr());
            let n = stream
                .read(&mut buf[old..old + to_read])
                .await
                .expect("rx direct zero-fill header");
            assert!(n > 0, "unexpected EOF reading frame header");
            buf.truncate(old + n);
        }

        let frame_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);
        let wire_len = FRAME_HEADER_LEN + frame_len;

        if buf.capacity() < wire_len {
            buf.reserve(wire_len - buf.len());
        }

        while buf.len() < wire_len {
            let old = buf.len();
            let to_read = (wire_len - old).min(chunk);
            buf.resize(old + to_read, 0);
            black_box(buf.as_ptr());
            let n = stream
                .read(&mut buf[old..old + to_read])
                .await
                .expect("rx direct zero-fill body");
            assert!(n > 0, "unexpected EOF reading frame body");
            buf.truncate(old + n);
        }

        assert_eq!(buf.len(), wire_len);
        assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
        assert_eq!(buf[wire_len - 1], FRAME_LAST_BYTE);
        black_box((buf[FRAME_HEADER_LEN], buf[wire_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Fills an internal scratch buffer from `stream`, optionally zero-filling it
/// before each `read`, and appends `count` bytes into `dst`.
async fn read_via_scratch(
    stream: &mut TcpStream,
    scratch: &mut [u8],
    pos: &mut usize,
    len: &mut usize,
    zero_fill: bool,
    dst: &mut Vec<u8>,
    count: usize,
) {
    let mut remaining = count;
    while remaining > 0 {
        if *pos == *len {
            if zero_fill {
                scratch.fill(0);
                black_box(scratch.as_ptr());
            }
            let n = stream.read(scratch).await.expect("rx scratch read");
            assert!(n > 0, "unexpected EOF reading into scratch");
            *pos = 0;
            *len = n;
        }
        let take = (*len - *pos).min(remaining);
        dst.extend_from_slice(&scratch[*pos..*pos + take]);
        *pos += take;
        remaining -= take;
    }
}

/// Reads 10 MiB frames on a `NonBuffered` stream through a `chunk`-sized
/// scratch buffer (either zero-filled per read or reused) into a fresh `Vec`.
async fn rx_nonbuffered_scratch(
    stream: &mut TcpStream,
    chunk: usize,
    zero_fill: bool,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut scratch = vec![0u8; chunk];
    let mut pos = 0usize;
    let mut len = 0usize;
    let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        hdr.clear();
        read_via_scratch(
            stream,
            &mut scratch,
            &mut pos,
            &mut len,
            zero_fill,
            &mut hdr,
            FRAME_HEADER_LEN,
        )
        .await;

        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        let mut frame = Vec::with_capacity(frame_len);
        read_via_scratch(
            stream,
            &mut scratch,
            &mut pos,
            &mut len,
            zero_fill,
            &mut frame,
            frame_len,
        )
        .await;

        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Reads 10 MiB frames on a `NonBuffered` stream directly into a reused frame
/// buffer in up-to-`chunk` slices with zero zero-filling and zero extra copy.
/// Reads are capped at the remaining bytes in the current header or frame so
/// no carry copy (`copy_within`) runs across frame boundaries.
async fn rx_nonbuffered_direct_reused(
    stream: &mut TcpStream,
    chunk: usize,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut buf = vec![0u8; RX_FRAME_WIRE_BYTES];
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        let mut filled = 0usize;
        while filled < FRAME_HEADER_LEN {
            let end = (filled + chunk).min(FRAME_HEADER_LEN);
            let n = stream
                .read(&mut buf[filled..end])
                .await
                .expect("rx direct reused header");
            assert!(n > 0, "unexpected EOF reading reused header");
            filled += n;
        }

        let frame_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);
        let wire_len = FRAME_HEADER_LEN + frame_len;

        while filled < wire_len {
            let end = (filled + chunk).min(wire_len);
            let n = stream
                .read(&mut buf[filled..end])
                .await
                .expect("rx direct reused body");
            assert!(n > 0, "unexpected EOF reading reused body");
            filled += n;
        }

        assert_eq!(filled, wire_len);
        assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
        assert_eq!(buf[wire_len - 1], FRAME_LAST_BYTE);
        black_box((buf[FRAME_HEADER_LEN], buf[wire_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Reads 10 MiB frames on a multishot-backed `TcpStream<Preallocated>` via
/// `AsyncRead::read_exact`, either allocating a fresh `Vec` per frame or
/// reusing one buffer.
async fn rx_multishot_async_read(
    stream: &mut TcpStream<Preallocated>,
    fresh_vec: bool,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut reused = if fresh_vec {
        Vec::new()
    } else {
        vec![0u8; RX_FRAME_PAYLOAD_BYTES]
    };
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        stream
            .read_exact(&mut hdr)
            .await
            .expect("multishot read_exact header");
        let frame_len = u32::from_be_bytes(hdr) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        if fresh_vec {
            let mut frame = vec![0u8; frame_len];
            stream
                .read_exact(&mut frame)
                .await
                .expect("multishot read_exact fresh body");
            assert_eq!(frame[0], FRAME_FIRST_BYTE);
            assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
            black_box((frame[0], frame[frame_len - 1]));
        } else {
            stream
                .read_exact(&mut reused)
                .await
                .expect("multishot read_exact reused body");
            assert_eq!(reused[0], FRAME_FIRST_BYTE);
            assert_eq!(reused[frame_len - 1], FRAME_LAST_BYTE);
            black_box((reused[0], reused[frame_len - 1]));
        }

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Reads `count` bytes from an `AsyncBufRead` stream via `fill_buf`/`consume`,
/// appending directly into `dst`.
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

/// Reads 10 MiB frames on a multishot-backed `TcpStream<Preallocated>` via
/// `AsyncBufRead` (`fill_buf` / `consume`) into a fresh `Vec<u8>` per frame.
async fn rx_multishot_buf_read(
    stream: &mut TcpStream<Preallocated>,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        hdr.clear();
        buf_read_into_vec(stream, &mut hdr, FRAME_HEADER_LEN).await;
        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        let mut frame = Vec::with_capacity(frame_len);
        buf_read_into_vec(stream, &mut frame, frame_len).await;

        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Reads 10 MiB frames on a `NonBuffered` stream directly into a fresh `Vec`
/// spare capacity using up-to-`chunk` `read_uninit` calls with no zero-fill.
/// Reads are capped at the remaining bytes in the current header or frame so
/// warmup never carries bytes across the measurement boundary.
///
/// The `Vec::set_len` calls are sound because `read_uninit` guarantees all `n`
/// bytes written into `spare[..to_read]` are initialized before returning.
async fn rx_nonbuffered_read_uninit_chunked(
    stream: &mut TcpStream,
    chunk: usize,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN);

        while buf.len() < FRAME_HEADER_LEN {
            let remaining = FRAME_HEADER_LEN - buf.len();
            let spare = buf.spare_capacity_mut();
            let to_read = spare.len().min(remaining).min(chunk);
            let n = stream
                .read_uninit(&mut spare[..to_read])
                .await
                .expect("rx read_uninit header")
                .len();
            assert!(n > 0, "unexpected EOF reading uninit header");
            let new_len = buf.len() + n;
            unsafe {
                buf.set_len(new_len);
            }
        }

        let frame_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);
        let wire_len = FRAME_HEADER_LEN + frame_len;

        if buf.capacity() < wire_len {
            buf.reserve(wire_len - buf.len());
        }

        while buf.len() < wire_len {
            let remaining = wire_len - buf.len();
            let spare = buf.spare_capacity_mut();
            let to_read = spare.len().min(remaining).min(chunk);
            let n = stream
                .read_uninit(&mut spare[..to_read])
                .await
                .expect("rx read_uninit body")
                .len();
            assert!(n > 0, "unexpected EOF reading uninit body");
            let new_len = buf.len() + n;
            unsafe {
                buf.set_len(new_len);
            }
        }

        assert_eq!(buf.len(), wire_len);
        assert_eq!(buf[FRAME_HEADER_LEN], FRAME_FIRST_BYTE);
        assert_eq!(buf[wire_len - 1], FRAME_LAST_BYTE);
        black_box((buf[FRAME_HEADER_LEN], buf[wire_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Reads 10 MiB frames on any `TcpStream<B>` directly into a fresh `Vec<u8>`
/// via `read_vec` (zero `unsafe`, zero zero-fill).
async fn rx_read_vec_fresh<B: glommio::net::RxBuf>(
    stream: &mut TcpStream<B>,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
    assert_eq!(hdr.capacity(), FRAME_HEADER_LEN);
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        hdr.clear();
        while hdr.len() < FRAME_HEADER_LEN {
            let n = stream.read_vec(&mut hdr).await.expect("rx read_vec header");
            assert!(n > 0, "unexpected EOF reading read_vec header");
        }

        let frame_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        assert_eq!(frame_len, RX_FRAME_PAYLOAD_BYTES);

        let mut frame = Vec::with_capacity(frame_len);
        assert_eq!(frame.capacity(), frame_len);
        while frame.len() < frame_len {
            let n = stream.read_vec(&mut frame).await.expect("rx read_vec body");
            assert!(n > 0, "unexpected EOF reading read_vec body");
        }

        assert_eq!(frame[0], FRAME_FIRST_BYTE);
        assert_eq!(frame[frame_len - 1], FRAME_LAST_BYTE);
        black_box((frame[0], frame[frame_len - 1]));

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Folds every byte in `slice` into a running wrapping `u64` checksum to force
/// a full in-place cache-line scan without allocating or copying.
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

/// Reads 10 MiB frames on a multishot-backed `TcpStream<Preallocated>` via
/// `AsyncBufRead` (`fill_buf` / `consume`), scanning every byte in place with
/// no application payload copy and zero per-frame allocation (`fill_buf` lends
/// contiguous ring arrivals directly and may coalesce short non-contiguous
/// arrivals into `Preallocated`).
async fn rx_multishot_buf_read_scan(
    stream: &mut TcpStream<Preallocated>,
    total_frames: usize,
    hist: &mut Histogram<u64>,
) -> (Duration, Duration) {
    let mut hdr = Vec::with_capacity(FRAME_HEADER_LEN);
    let mut bench_start = Instant::now();
    let mut cpu_start = thread_cpu();

    for frame_idx in 0..total_frames {
        if frame_idx == RX_WARMUP_FRAMES {
            let _ = glommio::executor().io_stats();
            bench_start = Instant::now();
            cpu_start = thread_cpu();
        }

        let frame_start = Instant::now();
        hdr.clear();
        buf_read_into_vec(stream, &mut hdr, FRAME_HEADER_LEN).await;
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

        if frame_idx >= RX_WARMUP_FRAMES {
            record_ns(hist, frame_start.elapsed());
        }
    }

    (
        bench_start.elapsed(),
        thread_cpu().saturating_sub(cpu_start),
    )
}

/// Probes whether the current kernel actually executes `io_uring`
/// provided-buffer multishot receives by arming a 1x64B ring and streaming
/// 256 bytes before draining: both bundled and plain multishot must increment
/// `recv_buffers_exhausted`, whereas fallback to plain reads leaves it at 0.
fn probe_multishot_supported() -> bool {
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
}

/// Runs one Suite 3 bulk 10 MiB framed RX case.
fn run_rx_case(cpus: &CpuPair, mode: RxMode, multishot_active: bool) -> RxResult {
    let total_frames = RX_WARMUP_FRAMES + RX_MEASURED_FRAMES;
    let measured_wire_bytes = RX_MEASURED_FRAMES * RX_FRAME_WIRE_BYTES;
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let sender = LocalExecutorBuilder::new(cpus.server.clone())
        .name("bench-rx-sender")
        .spawn(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind rx sender");
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            let mut stream = listener.accept().await.expect("accept rx receiver");
            stream.set_nodelay(true).expect("set rx sender nodelay");

            let frame = build_frame(RX_FRAME_PAYLOAD_BYTES);
            for _ in 0..total_frames {
                stream.write_all(&frame).await.expect("rx sender write_all");
            }
            stream.shutdown(Shutdown::Write).await.ok();

            let mut ack = [0u8; 1];
            let _ = stream.read(&mut ack).await;
        })
        .expect("spawn rx sender");

    let addr = addr_rx.recv().expect("receive rx sender addr");

    let mut receiver_builder =
        LocalExecutorBuilder::new(cpus.client.clone()).name("bench-rx-receiver");
    if mode.uses_multishot() {
        receiver_builder = receiver_builder.recv_buffers(RecvBuffers::exact(
            MULTISHOT_RING_COUNT,
            MULTISHOT_RING_BUF_BYTES,
        ));
    }

    let receiver = receiver_builder
        .spawn(move || async move {
            let raw = TcpStream::connect(addr).await.expect("connect rx sender");
            raw.set_nodelay(true).expect("set rx receiver nodelay");
            let mut hist = new_ns_histogram();

            let ((total_elapsed, cpu_elapsed), mem, recv_buffers_exhausted) = match mode {
                RxMode::NonBufferedDirectZeroFill(chunk) => {
                    let mut stream = raw;
                    let times = rx_nonbuffered_direct_zero_fill(
                        &mut stream,
                        chunk,
                        total_frames,
                        &mut hist,
                    )
                    .await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::NonBufferedScratchZeroFill(chunk) => {
                    let mut stream = raw;
                    let times =
                        rx_nonbuffered_scratch(&mut stream, chunk, true, total_frames, &mut hist)
                            .await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::NonBufferedScratchReused(chunk) => {
                    let mut stream = raw;
                    let times =
                        rx_nonbuffered_scratch(&mut stream, chunk, false, total_frames, &mut hist)
                            .await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::NonBufferedDirectReused(chunk) => {
                    let mut stream = raw;
                    let times =
                        rx_nonbuffered_direct_reused(&mut stream, chunk, total_frames, &mut hist)
                            .await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::NonBufferedReadUninitChunked(chunk) => {
                    let mut stream = raw;
                    let times = rx_nonbuffered_read_uninit_chunked(
                        &mut stream,
                        chunk,
                        total_frames,
                        &mut hist,
                    )
                    .await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::NonBufferedReadVecFreshVec => {
                    let mut stream = raw;
                    let times = rx_read_vec_fresh(&mut stream, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::MultishotReadVecFreshVec => {
                    let mut stream = raw.buffered_with(Preallocated::new(MULTISHOT_PREALLOC_BYTES));
                    let times = rx_read_vec_fresh(&mut stream, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::MultishotAsyncReadFreshVec => {
                    let mut stream = raw.buffered_with(Preallocated::new(MULTISHOT_PREALLOC_BYTES));
                    let times =
                        rx_multishot_async_read(&mut stream, true, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::MultishotAsyncReadReusedVec => {
                    let mut stream = raw.buffered_with(Preallocated::new(MULTISHOT_PREALLOC_BYTES));
                    let times =
                        rx_multishot_async_read(&mut stream, false, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::MultishotAsyncBufReadFreshVec => {
                    let mut stream = raw.buffered_with(Preallocated::new(MULTISHOT_PREALLOC_BYTES));
                    let times = rx_multishot_buf_read(&mut stream, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
                RxMode::MultishotAsyncBufReadScan => {
                    let mut stream = raw.buffered_with(Preallocated::new(MULTISHOT_PREALLOC_BYTES));
                    let times =
                        rx_multishot_buf_read_scan(&mut stream, total_frames, &mut hist).await;
                    let exhausted = glommio::executor()
                        .io_stats()
                        .all_rings()
                        .recv_buffers_exhausted();
                    let mem = ProcMem::current();
                    stream.write_all(&[1u8]).await.ok();
                    (times, mem, exhausted)
                }
            };

            RxResult {
                label: mode.label(multishot_active),
                gib_per_sec: (measured_wire_bytes as f64 / GIB) / total_elapsed.as_secs_f64(),
                p50_us: quantile_us(&hist, 50.0),
                p99_us: quantile_us(&hist, 99.0),
                cpu_us: cpu_elapsed.as_secs_f64() * 1_000_000.0 / RX_MEASURED_FRAMES as f64,
                mem,
                recv_buffers_exhausted,
            }
        })
        .expect("spawn rx receiver");

    let res = receiver.join().expect("join rx receiver");
    sender.join().expect("join rx sender");
    res
}

/// Prints a Suite 1 (128 B RPC ping-pong) table with a custom title.
fn print_ping_pong_table(title: &str, results: &[PingPongResult]) {
    if results.is_empty() {
        return;
    }
    println!("\n=== {title} ===");
    println!(
        "{:<44} | {:>8} | {:>8} | {:>9} | {:>8} | {:>8} | {:>9} | {:>8} | {:>12}",
        "Case",
        "p50 (us)",
        "p99 (us)",
        "p99.9(us)",
        "mean(us)",
        "cpu (us)",
        "req/s",
        "RSS(MiB)",
        "ProcHWM(MiB)"
    );
    println!("{}", "-".repeat(135));
    for r in results {
        println!(
            "{:<44} | {:>8.2} | {:>8.2} | {:>9.2} | {:>8.2} | {:>8.2} | {:>9.0} | {:>8.1} | {:>12.1}",
            r.label,
            r.p50_us,
            r.p99_us,
            r.p999_us,
            r.mean_us,
            r.cpu_us,
            r.rps,
            r.mem.rss_mib(),
            r.mem.proc_hwm_mib(),
        );
    }
}

/// Prints the Suite 2 (framed TX) table.
fn print_tx_table(results: &[TxResult]) {
    if results.is_empty() {
        return;
    }
    println!(
        "\n=== Suite 2: Framed TX (4B len + payload, {} MiB warmup + {} GiB measured) ===",
        TX_WARMUP_BYTES / (1024 * 1024),
        TX_MEASURED_BYTES / (1024 * 1024 * 1024)
    );
    println!(
        "{:<40} | {:>8} | {:>9} | {:>9} | {:>9} | {:>8} | {:>12}",
        "Case", "GiB/s", "p50 (us)", "p99 (us)", "cpu (us)", "RSS(MiB)", "ProcHWM(MiB)"
    );
    println!("{}", "-".repeat(114));
    for r in results {
        println!(
            "{:<40} | {:>8.2} | {:>9.2} | {:>9.2} | {:>9.2} | {:>8.1} | {:>12.1}",
            r.label,
            r.gib_per_sec,
            r.p50_us,
            r.p99_us,
            r.cpu_us,
            r.mem.rss_mib(),
            r.mem.proc_hwm_mib(),
        );
    }
}

/// Prints the Suite 3 (10 MiB framed RX) table.
fn print_rx_table(results: &[RxResult]) {
    if results.is_empty() {
        return;
    }
    println!(
        "\n=== Suite 3: 10 MiB Framed RX (4B len + 10 MiB payload, {} warmup + {} measured frames) ===",
        RX_WARMUP_FRAMES, RX_MEASURED_FRAMES
    );
    println!(
        "{:<60} | {:>8} | {:>9} | {:>9} | {:>9} | {:>8} | {:>12} | {:>9}",
        "Case",
        "GiB/s",
        "p50 (us)",
        "p99 (us)",
        "cpu (us)",
        "RSS(MiB)",
        "ProcHWM(MiB)",
        "exhausted"
    );
    println!("{}", "-".repeat(144));
    for r in results {
        println!(
            "{:<60} | {:>8.2} | {:>9.1} | {:>9.1} | {:>9.1} | {:>8.1} | {:>12.1} | {:>9}",
            r.label,
            r.gib_per_sec,
            r.p50_us,
            r.p99_us,
            r.cpu_us,
            r.mem.rss_mib(),
            r.mem.proc_hwm_mib(),
            r.recv_buffers_exhausted,
        );
    }
}

fn main() {
    let cli = CliConfig::from_args();
    let cpus = detect_cpu_pair();
    let multishot_active = probe_multishot_supported();

    println!("glommio tcp_datapath benchmark");
    println!("  kernel:    {}", kernel_release());
    println!("  cpu:       {}", cpu_model());
    println!("  allowed:   {}", cpus.allowed_raw);
    println!("  placement: {}", cpus.summary);
    println!(
        "  multishot: {}",
        if multishot_active {
            "active (verified via 1x64B ring probe)"
        } else {
            "unavailable (fallback to plain reads)"
        }
    );
    println!(
        "  memory:    ProcHWM is cumulative process-wide VmHWM (use --filter to isolate one case)"
    );
    println!("  socket:    127.0.0.1:0, TCP_NODELAY = true");
    if let Some(ref f) = cli.filter {
        println!("  filter:    {f}");
    }

    let ping_pong_modes = [
        PingPongMode::ZeroFill64K,
        PingPongMode::ZeroFill256K,
        PingPongMode::Reused512B,
        PingPongMode::Reused64K,
        PingPongMode::ReadUninit64K,
        PingPongMode::ReadUninit256K,
        PingPongMode::ReadVec64K,
    ];

    let tx_cases = [
        (16 * 1024, TxMode::Contiguous),
        (16 * 1024, TxMode::ManualVectored),
        (16 * 1024, TxMode::AllVectored),
        (128 * 1024, TxMode::Contiguous),
        (128 * 1024, TxMode::ManualVectored),
        (128 * 1024, TxMode::AllVectored),
        (1024 * 1024, TxMode::Contiguous),
        (1024 * 1024, TxMode::ManualVectored),
        (1024 * 1024, TxMode::AllVectored),
    ];

    let rx_modes = [
        RxMode::NonBufferedDirectZeroFill(64 * 1024),
        RxMode::NonBufferedDirectZeroFill(256 * 1024),
        RxMode::NonBufferedScratchZeroFill(64 * 1024),
        RxMode::NonBufferedScratchZeroFill(256 * 1024),
        RxMode::NonBufferedScratchReused(64 * 1024),
        RxMode::NonBufferedScratchReused(256 * 1024),
        RxMode::NonBufferedDirectReused(64 * 1024),
        RxMode::NonBufferedDirectReused(256 * 1024),
        RxMode::NonBufferedReadUninitChunked(64 * 1024),
        RxMode::NonBufferedReadUninitChunked(256 * 1024),
        RxMode::NonBufferedReadVecFreshVec,
        RxMode::MultishotReadVecFreshVec,
        RxMode::MultishotAsyncReadFreshVec,
        RxMode::MultishotAsyncReadReusedVec,
        RxMode::MultishotAsyncBufReadFreshVec,
        RxMode::MultishotAsyncBufReadScan,
    ];

    for round in 1..=cli.rounds {
        if cli.rounds > 1 {
            println!(
                "\n==================== Round {round}/{} ====================",
                cli.rounds
            );
        }

        let mut pp_results = Vec::new();
        for mode in ping_pong_modes {
            if cli.matches("pingpong rpc suite1 suite1a single", mode.label()) {
                pp_results.push(run_ping_pong_case(&cpus, mode));
            }
        }
        print_ping_pong_table(
            &format!(
                "Suite 1a: 128 B Framed RPC Ping-Pong (1 conn, {} warmup + {} measured)",
                RPC_WARMUP_ITERS, RPC_MEASURED_ITERS
            ),
            &pp_results,
        );

        let mut pp16_results = Vec::new();
        for mode in ping_pong_modes {
            if cli.matches("pingpong rpc suite1 suite1b concurrent", mode.label()) {
                pp16_results.push(run_concurrent_ping_pong_case(&cpus, mode));
            }
        }
        print_ping_pong_table(
            &format!(
                "Suite 1b: 128 B Framed RPC Ping-Pong ({} conns, {} warmup + {} measured / conn)",
                RPC_CONCURRENT_CONNS, RPC_CONCURRENT_WARMUP_PER_CONN, RPC_CONCURRENT_ITERS_PER_CONN
            ),
            &pp16_results,
        );

        let mut tx_results = Vec::new();
        for (size, mode) in tx_cases {
            let label = format!("{} {}", format_size_label(size), mode.label());
            if cli.matches("tx framed suite2", &label) {
                tx_results.push(run_tx_case(&cpus, size, mode));
            }
        }
        print_tx_table(&tx_results);

        let mut rx_results = Vec::new();
        for mode in rx_modes {
            let label = mode.label(multishot_active);
            if cli.matches("rx 10mib framed suite3", &label) {
                rx_results.push(run_rx_case(&cpus, mode, multishot_active));
            }
        }
        print_rx_table(&rx_results);
    }
}
