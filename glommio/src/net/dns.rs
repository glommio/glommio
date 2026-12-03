//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Native asynchronous DNS stub resolver built on `hickory-proto` wire
//! encoding/decoding and Glommio's shard-local `io_uring` [`UdpSocket`],
//! [`TcpStream`], and [`Timer`] primitives.
//!
//! IP literals, typed socket addresses, scoped IPv6 literals, and RFC 6761
//! `localhost` / `*.localhost` names resolve synchronously without touching the
//! filesystem or network. Hostname network queries execute natively on the
//! calling [`LocalExecutor`](crate::LocalExecutor)'s `io_uring` reactor with
//! shard-local singleflight coalescing, bounded per-shard socket concurrency
//! (`((RLIMIT_NOFILE / 4) / available_parallelism().max(4)).clamp(4, 64)`,
//! falling back to `16` if `RLIMIT_NOFILE` cannot be queried, with short
//! deadline-bounded backpressure retries on transient `EMFILE` / `ENFILE`), and
//! an `O(1)` LRU TTL cache. Each shard computes its socket concurrency cap once
//! from the process's soft `RLIMIT_NOFILE` and `available_parallelism()` when
//! that shard first initializes its resolver; raising `RLIMIT_NOFILE` afterward
//! does not resize an already-initialized shard's semaphore. System
//! `/etc/resolv.conf` and `/etc/hosts` loading and parsing run off the executor
//! thread on the executor's existing blocking thread pool (sharing parsed
//! `/etc/hosts` tables across executors via [`Arc`]); after the initial cold
//! load, post-cooldown reloads run stale-while-revalidate in the background
//! without delaying lookups.

use crate::{
    net::{TcpConnector, UdpSocket},
    sync::Semaphore,
    timer::Timer,
    GlommioError, Result, Task, TaskQueueHandle,
};
use futures_lite::{
    future::{poll_fn, zip},
    io::{AsyncReadExt, AsyncWriteExt},
};
use hickory_proto::{
    op::{Edns, Message, MessageType, OpCode, Query, ResponseCode},
    rr::{DNSClass, Name, RData, RecordType},
};
use smallvec::SmallVec;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{hash_map::RandomState, HashMap, HashSet},
    fmt,
    future::Future,
    hash::{BuildHasher, Hasher},
    io::{self, Read},
    iter::FusedIterator,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
    pin::Pin,
    rc::{Rc, Weak},
    sync::{Arc, Condvar, Mutex},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

/// Default per-attempt DNS query timeout matching `resolv.conf(5)`.
const DEFAULT_DNS_TIMEOUT: Duration = Duration::from_secs(5);

/// Default number of query attempts matching `resolv.conf(5)`.
const DEFAULT_DNS_ATTEMPTS: usize = 2;

/// Default `ndots` threshold matching `resolv.conf(5)`.
const DEFAULT_DNS_NDOTS: u8 = 1;

/// Default maximum number of cached `(name, record_type)` entries per shard.
const DEFAULT_DNS_CACHE_CAPACITY: usize = 1024;

/// Maximum number of nameservers read from `/etc/resolv.conf` per `resolv.conf(5)` (`MAXNS`).
const MAX_RESOLV_NAMESERVERS: usize = 3;

/// Maximum per-attempt timeout in seconds parsed from `/etc/resolv.conf` per `resolv.conf(5)`.
const MAX_RESOLV_TIMEOUT_SECS: u32 = 30;

/// Maximum query attempts parsed from `/etc/resolv.conf` per `resolv.conf(5)`.
const MAX_RESOLV_ATTEMPTS: u32 = 5;

/// Maximum `ndots` value accepted by `resolv.conf(5)` and [`DnsConfig::ndots`].
const MAX_DNS_NDOTS: u8 = 15;

/// Fallback maximum number of concurrent upstream DNS sockets open on a single
/// shard when `RLIMIT_NOFILE` cannot be queried or under Miri.
const DEFAULT_CONCURRENT_DNS_SOCKETS: u64 = 16;

/// Lower bound on the dynamic per-shard concurrent DNS socket cap derived from
/// soft `RLIMIT_NOFILE` and `available_parallelism()`.
const MIN_CONCURRENT_DNS_SOCKETS: u64 = 4;

/// Upper bound on the dynamic per-shard concurrent DNS socket cap derived from
/// soft `RLIMIT_NOFILE` and `available_parallelism()`.
const MAX_CONCURRENT_DNS_SOCKETS: u64 = 64;

/// Short backoff between retries when upstream DNS socket creation encounters
/// local resource exhaustion (`EMFILE` / `ENFILE` / `ENOBUFS` / `ENOMEM`).
const DNS_RESOURCE_EXHAUSTED_BACKOFF: Duration = Duration::from_millis(5);

fn dns_socket_permits_for_nofile(soft_nofile: u64, parallelism: u64) -> u64 {
    let process_budget = soft_nofile / 4;
    let shards = parallelism.max(4);
    (process_budget / shards).clamp(MIN_CONCURRENT_DNS_SOCKETS, MAX_CONCURRENT_DNS_SOCKETS)
}

fn default_dns_socket_permits() -> u64 {
    #[cfg(miri)]
    {
        DEFAULT_CONCURRENT_DNS_SOCKETS
    }
    #[cfg(not(miri))]
    {
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get() as u64);
        match rlimit::Resource::NOFILE.get() {
            Ok((soft, _hard)) => dns_socket_permits_for_nofile(soft, parallelism),
            Err(_) => DEFAULT_CONCURRENT_DNS_SOCKETS,
        }
    }
}

/// Maximum number of deduplicated IP records retained per `(name, record_type)` answer.
const MAX_RECORDS_PER_ENTRY: usize = 64;

/// Maximum number of distinct hosts-file paths retained in the process-wide shared cache.
const SHARED_HOSTS_CAPACITY: usize = 8;

/// Upper bound on the whole-lookup deadline budget to guard against `Instant` overflow.
const MAX_TOTAL_DNS_BUDGET: Duration = Duration::from_secs(450);

/// Maximum search-candidate multiplier applied to the outer hostname lookup deadline.
const MAX_SEARCH_BUDGET_MULTIPLIER: usize = 3;

/// EDNS0 UDP payload advertisement following DNS Flag Day 2020 recommendations.
const EDNS_UDP_PAYLOAD_SIZE: u16 = 1232;

/// Receive buffer size for UDP DNS datagrams, sized above [`EDNS_UDP_PAYLOAD_SIZE`]
/// so valid EDNS responses are not truncated by the kernel receive buffer.
const UDP_RECV_BUF_SIZE: usize = 4096;

/// Upper bound on positive record TTLs stored in the shard-local cache (24 hours).
const MAX_POSITIVE_TTL: Duration = Duration::from_secs(86_400);

/// Upper bound on negative (NXDOMAIN / NODATA) TTLs stored in the cache (5 minutes).
const MAX_NEGATIVE_TTL: Duration = Duration::from_secs(300);

/// Maximum number of CNAME redirection hops followed for a single query.
const MAX_CNAME_HOPS: usize = 8;

/// Minimum interval between metadata checks on `/etc/resolv.conf` and
/// `/etc/hosts` for live reload detection.
const SYSTEM_RELOAD_COOLDOWN: Duration = Duration::from_secs(5);

/// Defensive upper bound on bytes read from `/etc/resolv.conf` or `/etc/hosts`
/// during off-executor reload so large hosts files load completely while
/// pathological or virtual files cannot exhaust memory.
const MAX_SYSTEM_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Number of rejected UDP packets received before unconditionally yielding
/// cooperatively to sibling tasks on the same executor shard.
const UDP_REJECT_YIELD_INTERVAL: usize = 16;

/// Default Unix path to the resolver configuration file.
const SYSTEM_RESOLV_CONF_PATH: &str = "/etc/resolv.conf";

/// Default Unix path to the static hosts file.
const SYSTEM_HOSTS_PATH: &str = "/etc/hosts";

/// Fallback nameserver when `/etc/resolv.conf` is absent or lists none.
const FALLBACK_NAMESERVER: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53));

/// Structured DNS failure attached to an [`io::Error`] returned by
/// [`lookup_host`] or hostname-based [`crate::net::TcpStream::connect`] calls.
///
/// Callers can inspect the underlying DNS failure by downcasting from
/// [`io::Error::get_ref`], for example to distinguish an upstream DNS timeout
/// ([`DnsError::Timeout`]) from a TCP connect timeout (`ETIMEDOUT`).
///
/// # Examples
///
/// ```
/// use glommio::net::DnsError;
/// use std::io;
///
/// let err = io::Error::new(io::ErrorKind::TimedOut, DnsError::Timeout);
/// let dns_err = err.get_ref().and_then(|e| e.downcast_ref::<DnsError>());
/// assert_eq!(dns_err, Some(&DnsError::Timeout));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DnsError {
    /// No `A` or `AAAA` records were found for the requested hostname.
    NoRecords,
    /// An upstream DNS nameserver returned a non-success response code such as
    /// `SERVFAIL` or `REFUSED`.
    ServerFailure {
        /// Upstream nameserver socket address that returned the failure.
        server: SocketAddr,
        /// Wire DNS response code (`RCODE`), including extended EDNS0 codes.
        rcode: u16,
    },
    /// Upstream DNS resolution timed out before receiving a valid response.
    Timeout,
    /// No upstream DNS nameservers were configured.
    NoNameservers,
    /// An upstream DNS nameserver could not be reached due to a transport or
    /// socket error (such as connection refused or network unreachable).
    Unreachable {
        /// Upstream nameserver socket address that could not be reached.
        server: SocketAddr,
    },
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRecords => f.write_str("no DNS records found"),
            Self::ServerFailure { server, rcode } => {
                write!(f, "DNS server {server} returned response code {rcode}")
            }
            Self::Timeout => f.write_str("DNS query timed out"),
            Self::NoNameservers => f.write_str("no DNS nameservers configured"),
            Self::Unreachable { server } => write!(f, "DNS server {server} is unreachable"),
        }
    }
}

impl std::error::Error for DnsError {}

fn dns_no_records_error() -> io::Error {
    io::Error::other(DnsError::NoRecords)
}

fn dns_server_failure_error(server: SocketAddr, rcode: u16) -> io::Error {
    io::Error::other(DnsError::ServerFailure { server, rcode })
}

fn dns_timeout_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, DnsError::Timeout)
}

fn dns_no_nameservers_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, DnsError::NoNameservers)
}

fn is_resource_exhausted_io(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

fn wrap_nameserver_transport_error(server: SocketAddr, err: io::Error) -> io::Error {
    if err
        .get_ref()
        .and_then(|e| e.downcast_ref::<DnsError>())
        .is_some()
        || is_resource_exhausted_io(&err)
    {
        return err;
    }
    io::Error::new(err.kind(), DnsError::Unreachable { server })
}

fn clone_io_error(err: &io::Error) -> io::Error {
    if let Some(dns_err) = err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()) {
        return io::Error::new(err.kind(), dns_err.clone());
    }
    if let Some(raw) = err.raw_os_error() {
        return io::Error::from_raw_os_error(raw);
    }
    io::Error::new(err.kind(), err.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DnsConfigSource {
    System,
    Custom(Vec<SocketAddr>),
}

/// Configuration for a [`LocalExecutor`](crate::LocalExecutor)'s native
/// asynchronous DNS resolver.
///
/// By default ([`DnsConfig::system`]), each executor lazily reads and parses
/// `/etc/resolv.conf` and `/etc/hosts` off the executor thread on its
/// blocking thread pool on the first non-literal hostname lookup (sharing
/// parsed `/etc/hosts` tables across executors via [`Arc`]), while network DNS
/// queries execute natively on `io_uring`. After the initial load, periodic
/// file reload checks run stale-while-revalidate in the background after the
/// 5-second cooldown without blocking subsequent lookups. Executors that never
/// resolve hostnames perform zero startup I/O and zero resolver allocations.
///
/// Each shard divides a process-wide DNS file descriptor budget
/// (`soft_nofile / 4`, reserving 75% of process descriptors for the
/// application) across `std::thread::available_parallelism().max(4)`, clamping
/// the per-shard concurrent upstream DNS socket cap to `4..=64` (falling back
/// to `16` if `RLIMIT_NOFILE` cannot be queried), acquiring a permit before
/// starting each per-attempt exchange timeout and backing off briefly on
/// transient `EMFILE` / `ENFILE` socket exhaustion. The cap is computed once
/// from soft `RLIMIT_NOFILE` and `available_parallelism()` when a shard first
/// initializes its resolver; raising `RLIMIT_NOFILE` afterward does not resize
/// an already-initialized shard's semaphore.
///
/// Use [`DnsConfig::custom`] to point an executor at explicit upstream
/// nameserver socket addresses (including non-standard ports) without reading
/// `/etc/resolv.conf`.
///
/// Pass a `DnsConfig` to
/// [`LocalExecutorBuilder::dns_config`](crate::LocalExecutorBuilder::dns_config)
/// or
/// [`LocalExecutorPoolBuilder::dns_config`](crate::LocalExecutorPoolBuilder::dns_config).
///
/// # Examples
///
/// ```
/// use glommio::{net::DnsConfig, LocalExecutorBuilder};
/// use std::{net::SocketAddr, time::Duration};
///
/// let ns: SocketAddr = "127.0.0.1:5353".parse().unwrap();
/// let cfg = DnsConfig::custom([ns])
///     .timeout(Duration::from_secs(2))
///     .attempts(2)
///     .search_domains(["svc.internal"])
///     .ndots(1)
///     .use_hosts_file(false)
///     .cache_capacity(256);
///
/// let ex = LocalExecutorBuilder::default()
///     .dns_config(cfg)
///     .make()
///     .unwrap();
/// ex.run(async {});
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsConfig {
    source: DnsConfigSource,
    timeout: Option<Duration>,
    attempts: Option<usize>,
    search_domains: Option<Vec<String>>,
    ndots: Option<u8>,
    use_hosts_file: bool,
    cache_capacity: usize,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self::system()
    }
}

impl DnsConfig {
    /// Creates a configuration that lazily loads `/etc/resolv.conf` and
    /// `/etc/hosts` off the executor thread on the first hostname lookup and
    /// automatically reloads them (flushing the shard cache) when either file
    /// changes.
    #[must_use]
    pub fn system() -> Self {
        Self {
            source: DnsConfigSource::System,
            timeout: None,
            attempts: None,
            search_domains: None,
            ndots: None,
            use_hosts_file: true,
            cache_capacity: DEFAULT_DNS_CACHE_CAPACITY,
        }
    }

    /// Creates a configuration targeting the given upstream DNS nameservers
    /// directly (with explicit IP addresses and ports) instead of reading
    /// `/etc/resolv.conf`.
    ///
    /// Reading `/etc/hosts` remains enabled by default; call
    /// [`use_hosts_file(false)`](Self::use_hosts_file) to disable it.
    #[must_use]
    pub fn custom<I>(nameservers: I) -> Self
    where
        I: IntoIterator<Item = SocketAddr>,
    {
        Self {
            source: DnsConfigSource::Custom(nameservers.into_iter().collect()),
            timeout: None,
            attempts: None,
            search_domains: None,
            ndots: None,
            use_hosts_file: true,
            cache_capacity: DEFAULT_DNS_CACHE_CAPACITY,
        }
    }

    /// Sets the per-attempt timeout for each UDP or TCP DNS exchange.
    ///
    /// Overrides the `timeout` option from `/etc/resolv.conf` when using
    /// [`DnsConfig::system`]. Passing [`Duration::ZERO`] causes hostname
    /// lookups to fail with [`io::ErrorKind::InvalidInput`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    /// use std::time::Duration;
    ///
    /// let cfg = DnsConfig::system().timeout(Duration::from_secs(2));
    /// assert_ne!(cfg, DnsConfig::system());
    /// ```
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the number of full nameserver-list attempts before failing a query.
    ///
    /// Values below `1` are clamped to `1`. Overrides the `attempts` option
    /// from `/etc/resolv.conf` when using [`DnsConfig::system`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    ///
    /// let cfg = DnsConfig::system().attempts(3);
    /// assert_ne!(cfg, DnsConfig::system());
    /// ```
    #[must_use]
    pub fn attempts(mut self, attempts: usize) -> Self {
        self.attempts = Some(attempts);
        self
    }

    /// Sets the search domain list appended to relative hostnames.
    ///
    /// Overrides `search` / `domain` directives from `/etc/resolv.conf` when
    /// using [`DnsConfig::system`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    ///
    /// let cfg = DnsConfig::system().search_domains(["svc.internal", "corp.internal"]);
    /// assert_ne!(cfg, DnsConfig::system());
    /// ```
    #[must_use]
    pub fn search_domains<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.search_domains = Some(domains.into_iter().map(Into::into).collect());
        self
    }

    /// Sets the minimum number of dots a relative hostname must contain before
    /// an initial absolute query is tried ahead of
    /// [`search_domains`](Self::search_domains).
    ///
    /// Values above `15` are clamped to `15` per `resolv.conf(5)`. Overrides
    /// `options ndots` from `/etc/resolv.conf` when using [`DnsConfig::system`].
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    ///
    /// let cfg = DnsConfig::system().ndots(2);
    /// assert_ne!(cfg, DnsConfig::system());
    /// ```
    #[must_use]
    pub fn ndots(mut self, ndots: u8) -> Self {
        self.ndots = Some(ndots.min(MAX_DNS_NDOTS));
        self
    }

    /// Controls whether `/etc/hosts` is consulted before issuing network DNS
    /// queries.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    /// use std::net::SocketAddr;
    ///
    /// let ns: SocketAddr = "127.0.0.1:5353".parse().unwrap();
    /// let cfg = DnsConfig::custom([ns]).use_hosts_file(false);
    /// assert_ne!(cfg, DnsConfig::custom([ns]));
    /// ```
    #[must_use]
    pub fn use_hosts_file(mut self, enabled: bool) -> Self {
        self.use_hosts_file = enabled;
        self
    }

    /// Sets the maximum number of `(name, record_type)` entries retained in the
    /// shard-local TTL cache.
    ///
    /// Passing `0` disables caching completely.
    ///
    /// # Examples
    ///
    /// ```
    /// use glommio::net::DnsConfig;
    ///
    /// let cfg = DnsConfig::system().cache_capacity(256);
    /// assert_ne!(cfg, DnsConfig::system());
    /// ```
    #[must_use]
    pub fn cache_capacity(mut self, capacity: usize) -> Self {
        self.cache_capacity = capacity;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileFingerprint {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileLoadState {
    Unloaded,
    Absent,
    Loaded(FileFingerprint),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HostIp {
    ip: IpAddr,
    scope_id: u32,
}

impl HostIp {
    fn new(ip: IpAddr, scope_id: u32) -> Self {
        Self { ip, scope_id }
    }

    fn with_port(self, port: u16) -> SocketAddr {
        match self.ip {
            IpAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(v4, port)),
            IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, self.scope_id)),
        }
    }
}

fn parse_hosts_ip(token: &str) -> Option<HostIp> {
    if let Ok(ip) = token.parse::<IpAddr>() {
        return Some(HostIp::new(ip, 0));
    }
    let (addr_part, zone) = token.split_once('%')?;
    let v6 = addr_part.parse::<Ipv6Addr>().ok()?;
    let scope_id = resolve_ipv6_scope_id(zone).ok()?;
    Some(HostIp::new(IpAddr::V6(v6), scope_id))
}

/// Normalizes a hostname token from `/etc/hosts` into a lowercased ASCII key
/// without a trailing dot, returning `None` for syntactically invalid tokens.
fn normalize_hosts_key(raw: &str) -> Option<Cow<'_, str>> {
    let trimmed = raw.strip_suffix('.').unwrap_or(raw);
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    if trimmed.is_ascii() {
        let mut has_upper = false;
        for label in trimmed.split('.') {
            if label.is_empty() || label.len() > 63 {
                return None;
            }
            for b in label.bytes() {
                if b.is_ascii_control() || b.is_ascii_whitespace() {
                    return None;
                }
                if b.is_ascii_uppercase() {
                    has_upper = true;
                }
            }
        }
        return if has_upper {
            Some(Cow::Owned(trimmed.to_ascii_lowercase()))
        } else {
            Some(Cow::Borrowed(trimmed))
        };
    }

    let mut name = Name::from_str_relaxed(raw).ok()?;
    name.set_fqdn(true);
    let mut ascii = name.to_ascii();
    ascii.make_ascii_lowercase();
    let key = ascii.strip_suffix('.').unwrap_or(&ascii);
    if key.is_empty() {
        None
    } else {
        Some(Cow::Owned(key.to_owned()))
    }
}

#[derive(Debug, Clone, Default)]
struct HostsTable {
    entries: HashMap<Box<str>, SmallVec<[HostIp; 2]>>,
}

impl HostsTable {
    fn fallback_localhost() -> Self {
        let mut table = Self::default();
        let mut ips = SmallVec::new();
        ips.push(HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        ips.push(HostIp::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0));
        table.entries.insert(Box::from("localhost"), ips);
        table
    }

    fn parse(contents: &str) -> Self {
        let mut table = Self::default();
        for (line_idx, raw_line) in contents.lines().enumerate() {
            let line = if line_idx == 0 {
                raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
            } else {
                raw_line
            };
            let line = match line.split_once('#') {
                Some((before, _)) => before,
                None => line,
            }
            .trim();
            if line.is_empty() {
                continue;
            }
            let mut tokens = line.split_whitespace();
            let Some(ip_tok) = tokens.next() else {
                continue;
            };
            let Some(host_ip) = parse_hosts_ip(ip_tok) else {
                continue;
            };
            for host_tok in tokens {
                let Some(key) = normalize_hosts_key(host_tok) else {
                    continue;
                };
                if let Some(list) = table.entries.get_mut(key.as_ref()) {
                    if !list.contains(&host_ip) {
                        list.push(host_ip);
                    }
                } else {
                    let mut list = SmallVec::new();
                    list.push(host_ip);
                    table
                        .entries
                        .insert(key.into_owned().into_boxed_str(), list);
                }
            }
        }
        table
    }

    fn lookup(&self, fqdn: &Name) -> Option<&[HostIp]> {
        let mut ascii = fqdn.to_ascii();
        ascii.make_ascii_lowercase();
        let key = ascii.strip_suffix('.').unwrap_or(&ascii);
        self.entries.get(key).map(SmallVec::as_slice)
    }
}

struct SharedHostsEntry {
    path: PathBuf,
    fp: FileFingerprint,
    table: Arc<HostsTable>,
}

struct SharedHostsCache {
    entries: Vec<SharedHostsEntry>,
    in_progress: Vec<(PathBuf, FileFingerprint)>,
    retired: Vec<Arc<HostsTable>>,
}

/// Process-wide bounded cache of parsed `/etc/hosts` tables keyed by
/// `(path, FileFingerprint)` with blocking-thread singleflight coalescing and
/// deferred retirement so multiple executors share one `Arc<HostsTable>`
/// without duplicate cold parses and never free superseded large tables on an
/// executor thread.
static SHARED_HOSTS: (Mutex<SharedHostsCache>, Condvar) = (
    Mutex::new(SharedHostsCache {
        entries: Vec::new(),
        in_progress: Vec::new(),
        retired: Vec::new(),
    }),
    Condvar::new(),
);

#[cfg(test)]
static HOSTS_PARSE_COUNTERS: Mutex<Vec<(PathBuf, Arc<std::sync::atomic::AtomicUsize>)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
fn hosts_parse_counter_for(path: &Path) -> Arc<std::sync::atomic::AtomicUsize> {
    let mut counters = HOSTS_PARSE_COUNTERS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, counter)) = counters.iter().find(|(p, _)| p == path) {
        return Arc::clone(counter);
    }
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    counters.push((path.to_path_buf(), Arc::clone(&counter)));
    counter
}

#[cfg(all(test, not(miri)))]
static HOSTS_PARSE_THREADS: Mutex<Vec<(PathBuf, std::thread::ThreadId)>> = Mutex::new(Vec::new());

#[cfg(all(test, not(miri)))]
fn record_hosts_parse_thread(path: &Path) {
    let tid = std::thread::current().id();
    let mut threads = HOSTS_PARSE_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, recorded)) = threads.iter_mut().find(|(p, _)| p == path) {
        *recorded = tid;
    } else {
        threads.push((path.to_path_buf(), tid));
    }
}

#[cfg(all(test, not(miri)))]
fn last_hosts_parse_thread_id(path: &Path) -> Option<std::thread::ThreadId> {
    let threads = HOSTS_PARSE_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    threads.iter().find(|(p, _)| p == path).map(|(_, tid)| *tid)
}

/// Drops retired `Arc<HostsTable>` instances whose strong count has fallen to
/// `1` on the calling blocking worker thread outside the `SHARED_HOSTS` lock.
fn reap_retired_hosts_blocking() {
    let mut to_drop = Vec::new();
    {
        let mut cache = SHARED_HOSTS.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < cache.retired.len() {
            if Arc::strong_count(&cache.retired[i]) == 1 {
                to_drop.push(cache.retired.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    drop(to_drop);
}

struct SharedHostsInProgressGuard {
    path: PathBuf,
    fp: FileFingerprint,
    completed: bool,
}

impl SharedHostsInProgressGuard {
    fn finish(mut self, table: Arc<HostsTable>) -> Arc<HostsTable> {
        self.completed = true;
        let (lock, cvar) = &SHARED_HOSTS;
        let result = {
            let mut cache = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache
                .in_progress
                .iter()
                .position(|(p, f)| p == &self.path && f == &self.fp)
            {
                cache.in_progress.swap_remove(pos);
            }
            if let Some(pos) = cache
                .entries
                .iter()
                .position(|entry| entry.path == self.path && entry.fp == self.fp)
            {
                let entry = cache.entries.remove(pos);
                let existing = Arc::clone(&entry.table);
                cache.entries.push(entry);
                existing
            } else {
                if let Some(pos) = cache
                    .entries
                    .iter()
                    .position(|entry| entry.path == self.path)
                {
                    let superseded = cache.entries.remove(pos);
                    cache.retired.push(superseded.table);
                } else if cache.entries.len() >= SHARED_HOSTS_CAPACITY {
                    let evicted = cache.entries.remove(0);
                    cache.retired.push(evicted.table);
                }
                cache.entries.push(SharedHostsEntry {
                    path: self.path.clone(),
                    fp: self.fp.clone(),
                    table: Arc::clone(&table),
                });
                table
            }
        };
        cvar.notify_all();
        result
    }
}

impl Drop for SharedHostsInProgressGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let (lock, cvar) = &SHARED_HOSTS;
        {
            let mut cache = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache
                .in_progress
                .iter()
                .position(|(p, f)| p == &self.path && f == &self.fp)
            {
                cache.in_progress.swap_remove(pos);
            }
        }
        cvar.notify_all();
    }
}

enum SharedHostsClaim {
    Hit(Arc<HostsTable>),
    Leader(SharedHostsInProgressGuard),
}

/// Looks up `(path, fp)` in [`SHARED_HOSTS`] or claims exclusive parse
/// leadership on the calling blocking worker thread, waiting on the condition
/// variable if another blocking thread is already parsing the same snapshot.
fn shared_hosts_lookup_or_claim(path: &Path, fp: &FileFingerprint) -> SharedHostsClaim {
    let (lock, cvar) = &SHARED_HOSTS;
    let mut cache = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(pos) = cache
            .entries
            .iter()
            .position(|entry| entry.path == path && &entry.fp == fp)
        {
            let entry = cache.entries.remove(pos);
            let table = Arc::clone(&entry.table);
            cache.entries.push(entry);
            return SharedHostsClaim::Hit(table);
        }
        if cache.in_progress.iter().any(|(p, f)| p == path && f == fp) {
            cache = cvar.wait(cache).unwrap_or_else(|e| e.into_inner());
            continue;
        }
        cache.in_progress.push((path.to_path_buf(), fp.clone()));
        return SharedHostsClaim::Leader(SharedHostsInProgressGuard {
            path: path.to_path_buf(),
            fp: fp.clone(),
            completed: false,
        });
    }
}

fn read_open_file_capped(file: &mut std::fs::File, hint_len: u64) -> io::Result<Vec<u8>> {
    let initial_cap = usize::try_from(hint_len)
        .unwrap_or(16 * 1024)
        .min(MAX_SYSTEM_FILE_BYTES)
        .min(1024 * 1024);
    let mut data = Vec::with_capacity(initial_cap);
    file.take(MAX_SYSTEM_FILE_BYTES as u64)
        .read_to_end(&mut data)?;
    Ok(data)
}

/// Reads and parses `/etc/resolv.conf` on a blocking worker thread, comparing
/// metadata against `prev_fp` so unchanged files avoid re-reading or re-parsing.
fn load_resolv_blocking(path: &Path, prev_fp: Option<&FileFingerprint>) -> ParsedResolvReload {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ParsedResolvReload::Missing,
        Err(_) => return ParsedResolvReload::TransientError,
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => return ParsedResolvReload::TransientError,
    };
    if meta.is_dir() {
        return ParsedResolvReload::TransientError;
    }
    let fp = FileFingerprint::from_metadata(&meta);
    if prev_fp == Some(&fp) {
        return ParsedResolvReload::Unchanged;
    }
    let data = match read_open_file_capped(&mut file, meta.len()) {
        Ok(data) => data,
        Err(_) => return ParsedResolvReload::TransientError,
    };
    ParsedResolvReload::Loaded(fp, parse_resolv_conf_bytes(&data))
}

/// Reads and parses `/etc/hosts` on a blocking worker thread, reaping any
/// retired tables off the executor thread and reusing or coalescing parses via
/// [`SHARED_HOSTS`] when `(path, fp)` matches.
fn load_hosts_blocking(path: &Path, prev_fp: Option<&FileFingerprint>) -> ParsedHostsReload {
    reap_retired_hosts_blocking();

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ParsedHostsReload::Missing,
        Err(_) => return ParsedHostsReload::TransientError,
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => return ParsedHostsReload::TransientError,
    };
    if meta.is_dir() {
        return ParsedHostsReload::TransientError;
    }
    let fp = FileFingerprint::from_metadata(&meta);
    if prev_fp == Some(&fp) {
        return ParsedHostsReload::Unchanged;
    }
    let guard = match shared_hosts_lookup_or_claim(path, &fp) {
        SharedHostsClaim::Hit(shared) => return ParsedHostsReload::Loaded(fp, shared),
        SharedHostsClaim::Leader(guard) => guard,
    };
    let data = match read_open_file_capped(&mut file, meta.len()) {
        Ok(data) => data,
        Err(_) => return ParsedHostsReload::TransientError,
    };
    #[cfg(test)]
    {
        hosts_parse_counter_for(path).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(all(test, not(miri)))]
    {
        record_hosts_parse_thread(path);
    }
    let parsed = Arc::new(HostsTable::parse(&String::from_utf8_lossy(&data)));
    let shared = guard.finish(parsed);
    ParsedHostsReload::Loaded(fp, shared)
}

fn load_system_files_blocking(plan: ReloadPlan) -> (ParsedResolvReload, ParsedHostsReload) {
    let resolv = if plan.needs_resolv {
        load_resolv_blocking(&plan.resolv_path, plan.prev_resolv_fp.as_ref())
    } else {
        ParsedResolvReload::NotNeeded
    };
    let hosts = if plan.needs_hosts {
        load_hosts_blocking(&plan.hosts_path, plan.prev_hosts_fp.as_ref())
    } else {
        ParsedHostsReload::NotNeeded
    };
    (resolv, hosts)
}

#[derive(Debug, Clone)]
struct ParsedResolvConf {
    nameservers: Vec<SocketAddr>,
    search: Vec<Name>,
    ndots: u8,
    timeout: Duration,
    attempts: usize,
    use_vc: bool,
    no_aaaa: bool,
}

impl Default for ParsedResolvConf {
    fn default() -> Self {
        Self {
            nameservers: vec![FALLBACK_NAMESERVER],
            search: Vec::new(),
            ndots: DEFAULT_DNS_NDOTS,
            timeout: DEFAULT_DNS_TIMEOUT,
            attempts: DEFAULT_DNS_ATTEMPTS,
            use_vc: false,
            no_aaaa: false,
        }
    }
}

fn parse_search_domains<'a>(domains: impl IntoIterator<Item = &'a str>) -> Vec<Name> {
    let mut out = Vec::new();
    for raw in domains {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "--" || trimmed == "." {
            continue;
        }
        if let Ok(mut name) = Name::from_str_relaxed(trimmed) {
            name.set_fqdn(true);
            out.push(name);
        }
    }
    out
}

/// Parses a single `/etc/resolv.conf` `nameserver` token supporting IPv4,
/// IPv6, and scoped IPv6 with arbitrary Linux interface names (including `-`,
/// `.`, and `_`, such as `fe80::1%br-lan`).
fn parse_nameserver_addr<F>(token: &str, scope_resolver: &mut F) -> Option<SocketAddr>
where
    F: FnMut(&str) -> io::Result<u32>,
{
    if let Ok(ip) = token.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 53));
    }
    let (addr_part, zone) = token.split_once('%')?;
    let v6 = addr_part.parse::<Ipv6Addr>().ok()?;
    let scope_id = scope_resolver(zone).ok()?;
    Some(SocketAddr::V6(SocketAddrV6::new(v6, 53, 0, scope_id)))
}

fn parse_resolv_conf_bytes_with<F>(data: &[u8], mut scope_resolver: F) -> ParsedResolvConf
where
    F: FnMut(&str) -> io::Result<u32>,
{
    let text = String::from_utf8_lossy(data);
    let mut nameservers = Vec::new();
    let mut saw_nameserver = false;
    let mut other_directives = String::with_capacity(text.len());

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = if line_idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let uncommented = match line.find(['#', ';']) {
            Some(idx) => &line[..idx],
            None => line,
        };
        let mut tokens = uncommented.split_whitespace();
        if matches!(tokens.next(), Some("nameserver")) {
            saw_nameserver = true;
            if nameservers.len() < MAX_RESOLV_NAMESERVERS {
                if let Some(addr_tok) = tokens.next() {
                    if tokens.next().is_none() {
                        if let Some(sa) = parse_nameserver_addr(addr_tok, &mut scope_resolver) {
                            nameservers.push(sa);
                        }
                    }
                }
            }
            continue;
        }
        other_directives.push_str(line);
        other_directives.push('\n');
    }

    if !saw_nameserver {
        nameservers.push(FALLBACK_NAMESERVER);
    }

    let (cfg, _errors) = resolv_conf::Config::parse_with_errors(other_directives.as_bytes());
    let search = parse_search_domains(cfg.get_last_search_or_domain().map(String::as_str));
    let ndots = cfg.ndots.min(u32::from(MAX_DNS_NDOTS)) as u8;
    let timeout = Duration::from_secs(u64::from(cfg.timeout.clamp(1, MAX_RESOLV_TIMEOUT_SECS)));
    let attempts = cfg.attempts.clamp(1, MAX_RESOLV_ATTEMPTS) as usize;

    ParsedResolvConf {
        nameservers,
        search,
        ndots,
        timeout,
        attempts,
        use_vc: cfg.use_vc,
        no_aaaa: cfg.no_aaaa,
    }
}

fn parse_resolv_conf_bytes(data: &[u8]) -> ParsedResolvConf {
    parse_resolv_conf_bytes_with(data, resolve_ipv6_scope_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    name: Name,
    qtype: RecordType,
}

impl CacheKey {
    fn new(name: &Name, qtype: RecordType) -> Self {
        let mut normalized = name.clone();
        normalized.set_fqdn(true);
        Self {
            name: normalized.to_lowercase(),
            qtype,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CachedOutcome {
    Records(Vec<IpAddr>),
    NoData,
    NxDomain,
}

/// Sentinel index for the intrusive index-based doubly-linked LRU list.
const NONE_IDX: usize = usize::MAX;

#[derive(Debug)]
struct LruNode {
    key: CacheKey,
    outcome: CachedOutcome,
    expires_at: Instant,
    cname_hops: u8,
    prev: usize,
    next: usize,
}

/// `O(1)` shard-local LRU cache backed by a `HashMap<CacheKey, usize>` and an
/// index-based doubly-linked node arena with a free list.
///
/// TTL expiration is checked lazily on [`DnsCache::get`], while capacity
/// eviction on [`DnsCache::insert_until`] strictly evicts the LRU tail in
/// `O(1)` without scanning entries.
#[derive(Debug)]
struct DnsCache {
    capacity: usize,
    index: HashMap<CacheKey, usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    head: usize,
    tail: usize,
}

impl DnsCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NONE_IDX,
            tail: NONE_IDX,
        }
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_ref().expect("live LRU node");
            (node.prev, node.next)
        };
        if prev != NONE_IDX {
            self.nodes[prev].as_mut().expect("live prev node").next = next;
        } else {
            self.head = next;
        }
        if next != NONE_IDX {
            self.nodes[next].as_mut().expect("live next node").prev = prev;
        } else {
            self.tail = prev;
        }
        let node = self.nodes[idx].as_mut().expect("live LRU node");
        node.prev = NONE_IDX;
        node.next = NONE_IDX;
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let node = self.nodes[idx].as_mut().expect("live LRU node");
            node.prev = NONE_IDX;
            node.next = old_head;
        }
        if old_head != NONE_IDX {
            self.nodes[old_head].as_mut().expect("live head node").prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == idx {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn remove_idx(&mut self, idx: usize) {
        self.unlink(idx);
        let node = self.nodes[idx].take().expect("live LRU node");
        self.index.remove(&node.key);
        self.free.push(idx);
    }

    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<(CachedOutcome, Instant, u8)> {
        if self.capacity == 0 {
            return None;
        }
        let &idx = self.index.get(key)?;
        if now >= self.nodes[idx].as_ref().expect("live LRU node").expires_at {
            self.remove_idx(idx);
            return None;
        }
        self.move_to_front(idx);
        let node = self.nodes[idx].as_ref().expect("live LRU node");
        Some((node.outcome.clone(), node.expires_at, node.cname_hops))
    }

    fn insert_until(
        &mut self,
        key: CacheKey,
        outcome: CachedOutcome,
        expires_at: Instant,
        cname_hops: u8,
        now: Instant,
    ) {
        if self.capacity == 0 || now >= expires_at {
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            let node = self.nodes[idx].as_mut().expect("live LRU node");
            node.outcome = outcome;
            node.expires_at = expires_at;
            node.cname_hops = cname_hops;
            self.move_to_front(idx);
            return;
        }
        if self.index.len() >= self.capacity && self.tail != NONE_IDX {
            self.remove_idx(self.tail);
        }
        let node = LruNode {
            key: key.clone(),
            outcome,
            expires_at,
            cname_hops,
            prev: NONE_IDX,
            next: NONE_IDX,
        };
        let idx = if let Some(free_idx) = self.free.pop() {
            self.nodes[free_idx] = Some(node);
            free_idx
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        };
        self.index.insert(key, idx);
        self.push_front(idx);
    }

    #[cfg(test)]
    fn insert(
        &mut self,
        key: CacheKey,
        outcome: CachedOutcome,
        ttl: Duration,
        cname_hops: u8,
        now: Instant,
    ) {
        if let Some(expires_at) = now.checked_add(ttl) {
            self.insert_until(key, outcome, expires_at, cname_hops, now);
        }
    }

    fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = NONE_IDX;
        self.tail = NONE_IDX;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.index.len()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EffectiveConfig {
    epoch: u64,
    nameservers: Vec<SocketAddr>,
    search: Vec<Name>,
    ndots: u8,
    timeout: Duration,
    attempts: usize,
    use_vc: bool,
    no_aaaa: bool,
    hosts: Option<Arc<HostsTable>>,
}

impl EffectiveConfig {
    pub(crate) fn no_aaaa(&self) -> bool {
        self.no_aaaa
    }

    pub(crate) fn lookup_hosts(&self, fqdn: &Name, port: u16) -> Option<ResolvedAddrs> {
        let hosts = self.hosts.as_ref()?;
        let entries = hosts.lookup(fqdn)?;
        let addrs: Vec<SocketAddr> = entries.iter().map(|entry| entry.with_port(port)).collect();
        Some(ResolvedAddrs::from_vec(addrs))
    }
}

struct ReloadPlan {
    needs_resolv: bool,
    needs_hosts: bool,
    resolv_path: PathBuf,
    hosts_path: PathBuf,
    prev_resolv_fp: Option<FileFingerprint>,
    prev_hosts_fp: Option<FileFingerprint>,
}

enum ReloadDecision {
    Cached(Rc<EffectiveConfig>),
    Reload(Box<ReloadPlan>),
}

enum ParsedResolvReload {
    NotNeeded,
    Unchanged,
    Missing,
    Loaded(FileFingerprint, ParsedResolvConf),
    TransientError,
}

enum ParsedHostsReload {
    NotNeeded,
    Unchanged,
    Missing,
    Loaded(FileFingerprint, Arc<HostsTable>),
    TransientError,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InFlightKey {
    cache_key: CacheKey,
    epoch: u64,
}

enum InFlightTarget {
    Query(InFlightKey),
    Reload,
}

#[derive(Debug)]
enum InFlightOutcome<T> {
    Pending,
    Ready(T),
    Aborted,
}

#[derive(Debug)]
struct InFlightState<T> {
    outcome: InFlightOutcome<T>,
    waiters: Vec<(usize, Option<Waker>)>,
    next_waiter_id: usize,
    active_waiters: usize,
    driver: Option<Task<()>>,
}

impl<T> InFlightState<T> {
    fn new_with_one_waiter() -> Self {
        Self {
            outcome: InFlightOutcome::Pending,
            waiters: Vec::new(),
            next_waiter_id: 0,
            active_waiters: 1,
            driver: None,
        }
    }
}

fn remove_in_flight_slot(
    resolver: &Weak<RefCell<ShardDnsResolver>>,
    target: &InFlightTarget,
    slot_ptr: *const (),
) {
    let Some(resolver) = resolver.upgrade() else {
        return;
    };
    let Ok(mut res) = resolver.try_borrow_mut() else {
        return;
    };
    match target {
        InFlightTarget::Query(key) => {
            if res
                .in_flight
                .get(key)
                .is_some_and(|existing| std::ptr::eq(Rc::as_ptr(existing).cast::<()>(), slot_ptr))
            {
                res.in_flight.remove(key);
            }
        }
        InFlightTarget::Reload => {
            if res
                .in_flight_reload
                .as_ref()
                .is_some_and(|existing| std::ptr::eq(Rc::as_ptr(existing).cast::<()>(), slot_ptr))
            {
                res.in_flight_reload = None;
            }
        }
    }
}

/// Ensures an in-flight singleflight slot is always removed from
/// [`ShardDnsResolver`], detached from its own [`Task`] handle, and woken for
/// all waiters both on normal completion and on unexpected abort/unwind, never
/// holding any `RefCell` borrow across `.wake()` or task teardown.
struct InFlightDriverGuard<T> {
    resolver: Weak<RefCell<ShardDnsResolver>>,
    target: InFlightTarget,
    slot: Rc<RefCell<InFlightState<T>>>,
    completed: bool,
}

impl<T> InFlightDriverGuard<T> {
    fn complete(mut self, value: T) {
        self.completed = true;
        remove_in_flight_slot(
            &self.resolver,
            &self.target,
            Rc::as_ptr(&self.slot).cast::<()>(),
        );
        let (waiters, driver) = {
            let mut state = self.slot.borrow_mut();
            state.outcome = InFlightOutcome::Ready(value);
            (std::mem::take(&mut state.waiters), state.driver.take())
        };
        if let Some(driver) = driver {
            drop(driver.detach());
        }
        for (_, waker) in waiters {
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<T> Drop for InFlightDriverGuard<T> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        remove_in_flight_slot(
            &self.resolver,
            &self.target,
            Rc::as_ptr(&self.slot).cast::<()>(),
        );
        let (waiters, driver) = match self.slot.try_borrow_mut() {
            Ok(mut state) => {
                if matches!(state.outcome, InFlightOutcome::Pending) {
                    state.outcome = InFlightOutcome::Aborted;
                }
                (std::mem::take(&mut state.waiters), state.driver.take())
            }
            Err(_) => (Vec::new(), None),
        };
        if let Some(driver) = driver {
            drop(driver.detach());
        }
        for (_, waker) in waiters {
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

/// Cancellation-safe singleflight waiter future.
///
/// Dropping a non-final waiter removes only its own waker so remaining waiters
/// still receive the driver's completion. Dropping the final active waiter
/// cancels the driver task in place outside all `RefCell` borrows so sockets
/// and semaphore permits are released immediately.
struct InFlightWaiter<T> {
    resolver: Weak<RefCell<ShardDnsResolver>>,
    target: InFlightTarget,
    slot: Rc<RefCell<InFlightState<T>>>,
    waiter_id: Option<usize>,
    clone_value: fn(&T) -> T,
    done: bool,
}

impl<T> Future for InFlightWaiter<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(!this.done, "InFlightWaiter polled after completion");

        let mut displaced_waker: Option<Waker> = None;
        let poll_res = {
            let mut state = this.slot.borrow_mut();
            match &state.outcome {
                InFlightOutcome::Ready(val) => {
                    this.done = true;
                    Poll::Ready(Some((this.clone_value)(val)))
                }
                InFlightOutcome::Aborted => {
                    this.done = true;
                    Poll::Ready(None)
                }
                InFlightOutcome::Pending => {
                    match this.waiter_id {
                        Some(id) => {
                            if let Some((_, slot_waker)) =
                                state.waiters.iter_mut().find(|(wid, _)| *wid == id)
                            {
                                let needs_replace = slot_waker
                                    .as_ref()
                                    .is_none_or(|existing| !existing.will_wake(cx.waker()));
                                if needs_replace {
                                    displaced_waker = slot_waker.replace(cx.waker().clone());
                                }
                            } else {
                                state.waiters.push((id, Some(cx.waker().clone())));
                            }
                        }
                        None => {
                            let id = state.next_waiter_id;
                            state.next_waiter_id = state.next_waiter_id.wrapping_add(1);
                            this.waiter_id = Some(id);
                            state.waiters.push((id, Some(cx.waker().clone())));
                        }
                    }
                    Poll::Pending
                }
            }
        };
        drop(displaced_waker);
        poll_res
    }
}

impl<T> Drop for InFlightWaiter<T> {
    fn drop(&mut self) {
        let (removed_waker, is_last_pending, driver_to_cancel) = {
            let mut state = self.slot.borrow_mut();
            let removed_waker = if let Some(id) = self.waiter_id.take() {
                state
                    .waiters
                    .iter()
                    .position(|(wid, _)| *wid == id)
                    .and_then(|pos| state.waiters.swap_remove(pos).1)
            } else {
                None
            };
            state.active_waiters = state.active_waiters.saturating_sub(1);
            let is_last_pending =
                state.active_waiters == 0 && matches!(state.outcome, InFlightOutcome::Pending);
            let driver_to_cancel = if is_last_pending {
                state.driver.take()
            } else {
                None
            };
            (removed_waker, is_last_pending, driver_to_cancel)
        };
        drop(removed_waker);
        if is_last_pending {
            remove_in_flight_slot(
                &self.resolver,
                &self.target,
                Rc::as_ptr(&self.slot).cast::<()>(),
            );
        }
        if let Some(driver) = driver_to_cancel {
            driver.cancel_in_place();
            drop(driver);
        }
    }
}

fn clone_cached_result(res: &io::Result<CachedOutcome>) -> io::Result<CachedOutcome> {
    match res {
        Ok(outcome) => Ok(outcome.clone()),
        Err(err) => Err(clone_io_error(err)),
    }
}

/// Zero-allocation lazy holder stored in [`ExecutorContext`](crate::executor::ExecutorContext)
/// so constructing a [`LocalExecutor`](crate::LocalExecutor) performs zero heap
/// allocations for DNS until the first non-literal hostname lookup runs.
#[derive(Debug)]
pub(crate) enum LazyDnsResolver {
    Uninit(Option<DnsConfig>),
    Ready(Rc<RefCell<ShardDnsResolver>>),
    Unavailable,
}

impl LazyDnsResolver {
    pub(crate) fn new(config: DnsConfig) -> Self {
        Self::Uninit(Some(config))
    }

    pub(crate) fn unavailable() -> Self {
        Self::Unavailable
    }

    pub(crate) fn get_or_init(&mut self) -> Option<Rc<RefCell<ShardDnsResolver>>> {
        match self {
            Self::Ready(resolver) => Some(Rc::clone(resolver)),
            Self::Uninit(config) => {
                let cfg = config.take().unwrap_or_default();
                let resolver = Rc::new(RefCell::new(ShardDnsResolver::new(cfg)));
                *self = Self::Ready(Rc::clone(&resolver));
                Some(resolver)
            }
            Self::Unavailable => None,
        }
    }
}

type QueryInFlightSlot = Rc<RefCell<InFlightState<io::Result<CachedOutcome>>>>;
type ReloadInFlightSlot = Rc<RefCell<InFlightState<Rc<EffectiveConfig>>>>;

#[derive(Debug)]
struct BgReloadHandle {
    id: u64,
    task: Option<Task<()>>,
}

/// Clears a background stale-while-revalidate reload slot on completion or
/// unwind and detaches its own [`Task`] handle outside any `RefCell` borrow.
struct BgReloadGuard {
    resolver: Weak<RefCell<ShardDnsResolver>>,
    id: u64,
}

impl Drop for BgReloadGuard {
    fn drop(&mut self) {
        let task = self.resolver.upgrade().and_then(|resolver| {
            let mut res = resolver.try_borrow_mut().ok()?;
            if res.bg_reload.as_ref().is_some_and(|h| h.id == self.id) {
                res.bg_reload.take().and_then(|h| h.task)
            } else {
                None
            }
        });
        if let Some(task) = task {
            drop(task.detach());
        }
    }
}

/// Shard-local DNS resolver owned by an executor's
/// [`ExecutorContext`](crate::executor::ExecutorContext).
///
/// All borrows through `RefCell<ShardDnsResolver>` are strictly synchronous and
/// released before any `.await` point, waker wakeup, or task cancellation so
/// concurrent hostname lookups on the same shard never conflict.
#[derive(Debug)]
pub(crate) struct ShardDnsResolver {
    config: DnsConfig,
    resolv_state: FileLoadState,
    hosts_state: FileLoadState,
    resolv: Option<ParsedResolvConf>,
    hosts: Option<Arc<HostsTable>>,
    effective: Option<Rc<EffectiveConfig>>,
    last_system_check: Option<Instant>,
    reload_cooldown: Duration,
    cache: DnsCache,
    config_epoch: u64,
    rng_state: u64,
    resolv_path: Cow<'static, Path>,
    hosts_path: Cow<'static, Path>,
    socket_permits: Option<Rc<Semaphore>>,
    in_flight: HashMap<InFlightKey, QueryInFlightSlot>,
    in_flight_reload: Option<ReloadInFlightSlot>,
    bg_reload: Option<BgReloadHandle>,
    next_bg_reload_id: u64,
    #[cfg(test)]
    blocking_reloads: usize,
}

impl Drop for ShardDnsResolver {
    fn drop(&mut self) {
        let query_slots: Vec<QueryInFlightSlot> = self.in_flight.drain().map(|(_, v)| v).collect();
        let reload_slot = self.in_flight_reload.take();
        let bg_reload = self.bg_reload.take();

        for slot in query_slots {
            let (waiters, driver) = match slot.try_borrow_mut() {
                Ok(mut state) => (std::mem::take(&mut state.waiters), state.driver.take()),
                Err(_) => (Vec::new(), None),
            };
            drop(waiters);
            if let Some(driver) = driver {
                driver.cancel_in_place();
                drop(driver);
            }
        }
        if let Some(slot) = reload_slot {
            let (waiters, driver) = match slot.try_borrow_mut() {
                Ok(mut state) => (std::mem::take(&mut state.waiters), state.driver.take()),
                Err(_) => (Vec::new(), None),
            };
            drop(waiters);
            if let Some(driver) = driver {
                driver.cancel_in_place();
                drop(driver);
            }
        }
        if let Some(bg) = bg_reload {
            if let Some(task) = bg.task {
                task.cancel_in_place();
                drop(task);
            }
        }
    }
}

impl ShardDnsResolver {
    pub(crate) fn new(config: DnsConfig) -> Self {
        let capacity = config.cache_capacity;
        Self {
            config,
            resolv_state: FileLoadState::Unloaded,
            hosts_state: FileLoadState::Unloaded,
            resolv: None,
            hosts: None,
            effective: None,
            last_system_check: None,
            reload_cooldown: SYSTEM_RELOAD_COOLDOWN,
            cache: DnsCache::new(capacity),
            config_epoch: 0,
            rng_state: 0,
            resolv_path: Cow::Borrowed(Path::new(SYSTEM_RESOLV_CONF_PATH)),
            hosts_path: Cow::Borrowed(Path::new(SYSTEM_HOSTS_PATH)),
            socket_permits: None,
            in_flight: HashMap::new(),
            in_flight_reload: None,
            bg_reload: None,
            next_bg_reload_id: 0,
            #[cfg(test)]
            blocking_reloads: 0,
        }
    }

    #[cfg(all(test, not(miri)))]
    fn with_paths_and_cooldown(
        config: DnsConfig,
        resolv_path: PathBuf,
        hosts_path: PathBuf,
        reload_cooldown: Duration,
    ) -> Self {
        let capacity = config.cache_capacity;
        Self {
            config,
            resolv_state: FileLoadState::Unloaded,
            hosts_state: FileLoadState::Unloaded,
            resolv: None,
            hosts: None,
            effective: None,
            last_system_check: None,
            reload_cooldown,
            cache: DnsCache::new(capacity),
            config_epoch: 0,
            rng_state: 0,
            resolv_path: Cow::Owned(resolv_path),
            hosts_path: Cow::Owned(hosts_path),
            socket_permits: None,
            in_flight: HashMap::new(),
            in_flight_reload: None,
            bg_reload: None,
            next_bg_reload_id: 0,
            blocking_reloads: 0,
        }
    }

    fn socket_permits(&mut self) -> Rc<Semaphore> {
        Rc::clone(
            self.socket_permits
                .get_or_insert_with(|| Rc::new(Semaphore::new(default_dns_socket_permits()))),
        )
    }

    fn build_effective_config(&self) -> EffectiveConfig {
        let (nameservers, base_search, base_ndots, base_timeout, base_attempts, use_vc, no_aaaa) =
            match &self.config.source {
                DnsConfigSource::System => {
                    let parsed = self.resolv.as_ref().cloned().unwrap_or_default();
                    (
                        parsed.nameservers,
                        parsed.search,
                        parsed.ndots,
                        parsed.timeout,
                        parsed.attempts,
                        parsed.use_vc,
                        parsed.no_aaaa,
                    )
                }
                DnsConfigSource::Custom(ns) => (
                    ns.clone(),
                    Vec::new(),
                    DEFAULT_DNS_NDOTS,
                    DEFAULT_DNS_TIMEOUT,
                    DEFAULT_DNS_ATTEMPTS,
                    false,
                    false,
                ),
            };

        let search = match &self.config.search_domains {
            Some(domains) => parse_search_domains(domains.iter().map(String::as_str)),
            None => base_search,
        };
        let ndots = self.config.ndots.unwrap_or(base_ndots).min(MAX_DNS_NDOTS);
        let timeout = self.config.timeout.unwrap_or(base_timeout);
        let attempts = self.config.attempts.unwrap_or(base_attempts).max(1);
        let hosts = if self.config.use_hosts_file {
            Some(
                self.hosts
                    .as_ref()
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::new(HostsTable::fallback_localhost())),
            )
        } else {
            None
        };

        EffectiveConfig {
            epoch: self.config_epoch,
            nameservers,
            search,
            ndots,
            timeout,
            attempts,
            use_vc,
            no_aaaa,
            hosts,
        }
    }

    fn plan_system_reload(&mut self, now: Instant) -> ReloadDecision {
        let needs_resolv = matches!(self.config.source, DnsConfigSource::System);
        let needs_hosts = self.config.use_hosts_file;

        if !needs_resolv && !needs_hosts {
            if let Some(eff) = &self.effective {
                return ReloadDecision::Cached(Rc::clone(eff));
            }
            let eff = Rc::new(self.build_effective_config());
            self.effective = Some(Rc::clone(&eff));
            return ReloadDecision::Cached(eff);
        }

        if let Some(eff) = &self.effective {
            if self
                .last_system_check
                .is_some_and(|last| now.saturating_duration_since(last) < self.reload_cooldown)
            {
                return ReloadDecision::Cached(Rc::clone(eff));
            }
        }

        let prev_resolv_fp = match &self.resolv_state {
            FileLoadState::Loaded(fp) => Some(fp.clone()),
            FileLoadState::Unloaded | FileLoadState::Absent => None,
        };
        let prev_hosts_fp = match &self.hosts_state {
            FileLoadState::Loaded(fp) => Some(fp.clone()),
            FileLoadState::Unloaded | FileLoadState::Absent => None,
        };

        ReloadDecision::Reload(Box::new(ReloadPlan {
            needs_resolv,
            needs_hosts,
            resolv_path: self.resolv_path.as_ref().to_path_buf(),
            hosts_path: self.hosts_path.as_ref().to_path_buf(),
            prev_resolv_fp,
            prev_hosts_fp,
        }))
    }

    fn apply_system_reload(
        &mut self,
        now: Instant,
        resolv_reload: ParsedResolvReload,
        hosts_reload: ParsedHostsReload,
    ) -> Rc<EffectiveConfig> {
        let had_prior_effective = self.effective.is_some();
        let mut state_changed = false;

        match resolv_reload {
            ParsedResolvReload::NotNeeded
            | ParsedResolvReload::Unchanged
            | ParsedResolvReload::TransientError => {}
            ParsedResolvReload::Missing => {
                if self.resolv_state != FileLoadState::Absent {
                    self.resolv = Some(ParsedResolvConf::default());
                    self.resolv_state = FileLoadState::Absent;
                    state_changed = true;
                }
            }
            ParsedResolvReload::Loaded(fp, parsed) => {
                let next_state = FileLoadState::Loaded(fp);
                if self.resolv_state != next_state {
                    self.resolv = Some(parsed);
                    self.resolv_state = next_state;
                    state_changed = true;
                }
            }
        }

        match hosts_reload {
            ParsedHostsReload::NotNeeded
            | ParsedHostsReload::Unchanged
            | ParsedHostsReload::TransientError => {}
            ParsedHostsReload::Missing => {
                if self.hosts_state != FileLoadState::Absent {
                    self.hosts = Some(Arc::new(HostsTable::fallback_localhost()));
                    self.hosts_state = FileLoadState::Absent;
                    state_changed = true;
                }
            }
            ParsedHostsReload::Loaded(fp, table) => {
                let next_state = FileLoadState::Loaded(fp);
                if self.hosts_state != next_state {
                    self.hosts = Some(table);
                    self.hosts_state = next_state;
                    state_changed = true;
                }
            }
        }

        self.last_system_check = Some(self.last_system_check.map_or(now, |prev| prev.max(now)));

        if state_changed && had_prior_effective {
            self.config_epoch = self.config_epoch.wrapping_add(1);
            self.cache.clear();
        }

        if state_changed || self.effective.is_none() {
            self.effective = Some(Rc::new(self.build_effective_config()));
        }

        Rc::clone(self.effective.as_ref().expect("effective config populated"))
    }

    fn next_txid(&mut self) -> u16 {
        generate_txid(&mut self.rng_state)
    }

    fn cache_get(
        &mut self,
        expected_epoch: u64,
        key: &CacheKey,
        now: Instant,
    ) -> Option<(CachedOutcome, Instant, u8)> {
        if self.config_epoch != expected_epoch {
            return None;
        }
        self.cache.get(key, now)
    }

    fn cache_insert_until(
        &mut self,
        expected_epoch: u64,
        key: CacheKey,
        outcome: CachedOutcome,
        expires_at: Instant,
        cname_hops: u8,
        now: Instant,
    ) {
        if self.config_epoch == expected_epoch {
            self.cache
                .insert_until(key, outcome, expires_at, cname_hops, now);
        }
    }
}

async fn prepare_lookup(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    now: Instant,
) -> Rc<EffectiveConfig> {
    enum ReloadAction {
        Cached(Rc<EffectiveConfig>),
        BackgroundReload {
            eff: Rc<EffectiveConfig>,
            plan: Box<ReloadPlan>,
            id: u64,
        },
        Join(ReloadInFlightSlot),
        Start(Box<ReloadPlan>, ReloadInFlightSlot),
    }

    loop {
        let action = {
            let mut res = resolver.borrow_mut();
            match res.plan_system_reload(now) {
                ReloadDecision::Cached(eff) => ReloadAction::Cached(eff),
                ReloadDecision::Reload(plan) => {
                    if let Some(eff) = res.effective.as_ref().map(Rc::clone) {
                        if res.bg_reload.is_some() || res.in_flight_reload.is_some() {
                            ReloadAction::Cached(eff)
                        } else {
                            #[cfg(test)]
                            {
                                res.blocking_reloads = res.blocking_reloads.saturating_add(1);
                            }
                            res.next_bg_reload_id = res.next_bg_reload_id.wrapping_add(1);
                            let id = res.next_bg_reload_id;
                            res.bg_reload = Some(BgReloadHandle { id, task: None });
                            ReloadAction::BackgroundReload { eff, plan, id }
                        }
                    } else if let Some(existing) = res.in_flight_reload.as_ref() {
                        ReloadAction::Join(Rc::clone(existing))
                    } else {
                        #[cfg(test)]
                        {
                            res.blocking_reloads = res.blocking_reloads.saturating_add(1);
                        }
                        let slot = Rc::new(RefCell::new(InFlightState::new_with_one_waiter()));
                        res.in_flight_reload = Some(Rc::clone(&slot));
                        ReloadAction::Start(plan, slot)
                    }
                }
            }
        };

        let slot = match action {
            ReloadAction::Cached(eff) => return eff,
            ReloadAction::BackgroundReload { eff, plan, id } => {
                let resolver_weak = Rc::downgrade(resolver);
                let task = crate::spawn_local_into(
                    async move {
                        let _guard = BgReloadGuard {
                            resolver: Weak::clone(&resolver_weak),
                            id,
                        };
                        let (resolv_reload, hosts_reload) = crate::executor()
                            .spawn_blocking(move || load_system_files_blocking(*plan))
                            .await;
                        let Some(resolver_rc) = resolver_weak.upgrade() else {
                            return;
                        };
                        let _ = resolver_rc.borrow_mut().apply_system_reload(
                            now,
                            resolv_reload,
                            hosts_reload,
                        );
                    },
                    TaskQueueHandle::default(),
                )
                .expect("default task queue always exists");

                let cancel_now = {
                    let mut res = resolver.borrow_mut();
                    if let Some(handle) = res.bg_reload.as_mut().filter(|h| h.id == id) {
                        handle.task = Some(task);
                        None
                    } else {
                        Some(task)
                    }
                };
                if let Some(task) = cancel_now {
                    task.cancel_in_place();
                    drop(task);
                }
                return eff;
            }
            ReloadAction::Join(slot) => {
                slot.borrow_mut().active_waiters += 1;
                slot
            }
            ReloadAction::Start(plan, slot) => {
                let resolver_weak = Rc::downgrade(resolver);
                let slot_for_driver = Rc::clone(&slot);
                let task = crate::spawn_local_into(
                    async move {
                        let guard = InFlightDriverGuard {
                            resolver: Weak::clone(&resolver_weak),
                            target: InFlightTarget::Reload,
                            slot: slot_for_driver,
                            completed: false,
                        };
                        let (resolv_reload, hosts_reload) = crate::executor()
                            .spawn_blocking(move || load_system_files_blocking(*plan))
                            .await;
                        let Some(resolver_rc) = resolver_weak.upgrade() else {
                            return;
                        };
                        let eff = resolver_rc.borrow_mut().apply_system_reload(
                            now,
                            resolv_reload,
                            hosts_reload,
                        );
                        guard.complete(eff);
                    },
                    TaskQueueHandle::default(),
                )
                .expect("default task queue always exists");

                let cancel_now = {
                    let mut state = slot.borrow_mut();
                    if matches!(state.outcome, InFlightOutcome::Pending) && state.active_waiters > 0
                    {
                        state.driver = Some(task);
                        None
                    } else {
                        Some(task)
                    }
                };
                if let Some(task) = cancel_now {
                    task.cancel_in_place();
                    drop(task);
                }
                slot
            }
        };

        let waiter = InFlightWaiter {
            resolver: Rc::downgrade(resolver),
            target: InFlightTarget::Reload,
            slot,
            waiter_id: None,
            clone_value: Rc::clone,
            done: false,
        };
        if let Some(eff) = waiter.await {
            return eff;
        }
    }
}

/// Generates an unpredictable 16-bit DNS transaction ID.
///
/// Uses non-blocking `libc::getrandom(2)` (`GRND_NONBLOCK`) on Linux targets
/// outside Miri so executor threads never block during early boot, falling back
/// to a SplitMix64 stream seeded from [`RandomState`] under Miri or if
/// `getrandom` returns `EAGAIN` or another error.
///
/// # Safety
///
/// Passes a valid writable 2-byte stack buffer `&mut buf` with its exact length
/// `2` and `libc::GRND_NONBLOCK` to `libc::getrandom`.
fn generate_txid(rng_state: &mut u64) -> u16 {
    #[cfg(not(miri))]
    {
        let mut buf = [0u8; 2];
        loop {
            let ret = unsafe {
                libc::getrandom(
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    2,
                    libc::GRND_NONBLOCK,
                )
            };
            if ret == 2 {
                return u16::from_ne_bytes(buf);
            }
            if ret < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
    }

    if *rng_state == 0 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_usize(rng_state as *const u64 as usize);
        let seed = hasher.finish();
        *rng_state = if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        };
    }
    *rng_state = rng_state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *rng_state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z >> 48) as u16
}

/// Resolves an IPv6 interface scope identifier (`"lo"`, `"eth0"`, or a positive
/// decimal interface index) synchronously via `libc::if_nametoindex(3)`.
///
/// # Safety
///
/// `c_name` is a valid NUL-terminated [`std::ffi::CString`] whose pointer stays
/// alive for the entire duration of the `libc::if_nametoindex` call.
fn resolve_ipv6_scope_id(zone: &str) -> io::Result<u32> {
    if zone.is_empty() || zone.contains('%') || zone.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid IPv6 scope identifier",
        ));
    }
    if zone.bytes().all(|b| b.is_ascii_digit()) {
        return zone.parse::<u32>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid numeric IPv6 scope identifier",
            )
        });
    }

    #[cfg(miri)]
    {
        if zone == "lo" {
            Ok(1)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown IPv6 network interface scope: {zone}"),
            ))
        }
    }

    #[cfg(not(miri))]
    {
        let c_name = std::ffi::CString::new(zone).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPv6 scope identifier contains interior NUL byte",
            )
        })?;
        let idx = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        if idx == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown IPv6 network interface scope: {zone}"),
            ));
        }
        Ok(idx)
    }
}

fn glommio_err_to_io(err: GlommioError<()>) -> io::Error {
    match err {
        GlommioError::IoError(io_err) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

/// Polls `fut` until completion or until `deadline` expires, returning
/// [`DnsError::Timeout`] on expiry without allocating a timer if `fut` finishes
/// eagerly.
async fn with_deadline<F, T>(deadline: Instant, fut: F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut fut = std::pin::pin!(fut);
    let mut timer: Option<Timer> = None;
    poll_fn(|cx| {
        if Instant::now() >= deadline {
            return Poll::Ready(Err(dns_timeout_error()));
        }
        if let Poll::Ready(res) = fut.as_mut().poll(cx) {
            return Poll::Ready(res);
        }
        let timer = match timer.as_mut() {
            Some(timer) => timer,
            None => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Poll::Ready(Err(dns_timeout_error()));
                };
                if rem.is_zero() {
                    return Poll::Ready(Err(dns_timeout_error()));
                }
                timer.insert(Timer::new(rem))
            }
        };
        if Pin::new(timer).poll(cx).is_ready() {
            return Poll::Ready(Err(dns_timeout_error()));
        }
        Poll::Pending
    })
    .await
}

fn build_query_wire(
    txid: u16,
    qname: &Name,
    qtype: RecordType,
    edns0: bool,
) -> io::Result<Vec<u8>> {
    let mut name = qname.clone();
    name.set_fqdn(true);
    let mut msg = Message::new(txid, MessageType::Query, OpCode::Query);
    msg.metadata.recursion_desired = true;
    msg.add_query(Query::query(name, qtype));
    if edns0 {
        let mut edns = Edns::new();
        edns.set_max_payload(EDNS_UDP_PAYLOAD_SIZE);
        msg.set_edns(edns);
    }
    msg.to_vec()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
}

/// Strictly validates a raw wire DNS response per RFC 5452: transaction ID,
/// `MessageType::Response`, `OpCode::Query`, and exact matching `(name, type, IN)`
/// question entry.
fn validate_response(
    bytes: &[u8],
    expected_txid: u16,
    expected_qname: &Name,
    expected_qtype: RecordType,
) -> Option<Message> {
    let msg = Message::from_vec(bytes).ok()?;
    if msg.metadata.id != expected_txid {
        return None;
    }
    if msg.metadata.message_type != MessageType::Response {
        return None;
    }
    if msg.metadata.op_code != OpCode::Query {
        return None;
    }
    if msg.queries.len() != 1 {
        return None;
    }
    let query = &msg.queries[0];
    if query.query_class != DNSClass::IN || query.query_type != expected_qtype {
        return None;
    }
    let mut qname = expected_qname.clone();
    qname.set_fqdn(true);
    let mut resp_qname = query.name.clone();
    resp_qname.set_fqdn(true);
    if resp_qname != qname {
        return None;
    }
    Some(msg)
}

/// Checks whether a kernel-truncated UDP DNS packet (`MSG_TRUNC`) carries a
/// valid 12-byte RFC 1035 response header matching `expected_txid` and
/// `OpCode::Query`, so oversized replies trigger TCP fallback while mismatched
/// spoofed packets are still ignored.
fn is_matching_truncated_header(bytes: &[u8], expected_txid: u16) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let txid = u16::from_be_bytes([bytes[0], bytes[1]]);
    let flags_hi = bytes[2];
    let is_response = (flags_hi & 0x80) != 0;
    let is_query_opcode = (flags_hi & 0x78) == 0;
    txid == expected_txid && is_response && is_query_opcode
}

fn clamp_positive_ttl(ttl_secs: u32) -> Duration {
    if ttl_secs == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(u64::from(ttl_secs)).min(MAX_POSITIVE_TTL)
    }
}

fn has_soa_authority(msg: &Message) -> bool {
    msg.authorities
        .iter()
        .any(|record| record.dns_class == DNSClass::IN && matches!(record.data, RData::SOA(_)))
}

fn extract_negative_ttl(msg: &Message) -> Duration {
    for record in &msg.authorities {
        if record.dns_class != DNSClass::IN {
            continue;
        }
        if let RData::SOA(soa) = &record.data {
            let secs = record.ttl.min(soa.minimum);
            if secs == 0 {
                return Duration::ZERO;
            }
            return Duration::from_secs(u64::from(secs)).min(MAX_NEGATIVE_TTL);
        }
    }
    Duration::ZERO
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnswerExtraction {
    Records { ips: Vec<IpAddr>, min_ttl: u32 },
    FollowCname { target: Name, min_ttl: u32 },
    NoData,
    CnameLimitOrLoop,
}

/// Extracts up to [`MAX_RECORDS_PER_ENTRY`] deduplicated `A` or `AAAA` records
/// matching `start_name` from `msg.answers`, walking any in-packet CNAME chain
/// up to [`MAX_CNAME_HOPS`] while ignoring unsolicited records whose owner name
/// does not match the chain.
fn extract_answer_ips(
    msg: &Message,
    start_name: &Name,
    qtype: RecordType,
    visited: &mut Vec<Name>,
    hops: &mut usize,
) -> AnswerExtraction {
    let mut current = start_name.clone();
    current.set_fqdn(true);
    current = current.to_lowercase();
    if !visited.contains(&current) {
        visited.push(current.clone());
    }
    let mut min_ttl = u32::MAX;
    let mut followed_cname = false;

    loop {
        let mut ips = Vec::new();
        let mut seen: Option<HashSet<IpAddr>> = None;
        for record in &msg.answers {
            if record.dns_class != DNSClass::IN {
                continue;
            }
            let mut owner = record.name.clone();
            owner.set_fqdn(true);
            if owner != current {
                continue;
            }
            let ip = match (qtype, &record.data) {
                (RecordType::A, RData::A(a)) => Some(IpAddr::V4(a.0)),
                (RecordType::AAAA, RData::AAAA(aaaa)) => Some(IpAddr::V6(aaaa.0)),
                _ => None,
            };
            if let Some(ip) = ip {
                min_ttl = min_ttl.min(record.ttl);
                if ips.len() < MAX_RECORDS_PER_ENTRY {
                    let is_new = match seen.as_mut() {
                        Some(set) => set.insert(ip),
                        None if ips.len() < 8 => !ips.contains(&ip),
                        None => {
                            let mut set: HashSet<IpAddr> = ips.iter().copied().collect();
                            let inserted = set.insert(ip);
                            seen = Some(set);
                            inserted
                        }
                    };
                    if is_new {
                        ips.push(ip);
                    }
                }
            }
        }
        if !ips.is_empty() {
            return AnswerExtraction::Records { ips, min_ttl };
        }

        let mut next_cname = None;
        for record in &msg.answers {
            if record.dns_class != DNSClass::IN {
                continue;
            }
            let mut owner = record.name.clone();
            owner.set_fqdn(true);
            if owner != current {
                continue;
            }
            if let RData::CNAME(cname) = &record.data {
                let mut target = cname.0.clone();
                target.set_fqdn(true);
                next_cname = Some((target.to_lowercase(), record.ttl));
                break;
            }
        }

        let Some((target, cname_ttl)) = next_cname else {
            if followed_cname {
                return AnswerExtraction::FollowCname {
                    target: current,
                    min_ttl,
                };
            }
            return AnswerExtraction::NoData;
        };

        if *hops >= MAX_CNAME_HOPS || visited.contains(&target) {
            return AnswerExtraction::CnameLimitOrLoop;
        }
        min_ttl = min_ttl.min(cname_ttl);
        *hops += 1;
        visited.push(target.clone());
        current = target;
        followed_cname = true;
    }
}

/// Walks any matching in-packet CNAME chain carried by an `NXDomain` response
/// starting from `start_name`, returning `(min_cname_ttl, exceeded_or_looped)`
/// (RFC 2308) while updating `visited` and `hops`.
fn extract_nxdomain_cname_ttl(
    msg: &Message,
    start_name: &Name,
    visited: &mut Vec<Name>,
    hops: &mut usize,
) -> (Option<u32>, bool) {
    let mut current = start_name.clone();
    current.set_fqdn(true);
    current = current.to_lowercase();
    if !visited.contains(&current) {
        visited.push(current.clone());
    }
    let mut min_ttl: Option<u32> = None;

    loop {
        let mut next_cname = None;
        for record in &msg.answers {
            if record.dns_class != DNSClass::IN {
                continue;
            }
            let mut owner = record.name.clone();
            owner.set_fqdn(true);
            if owner != current {
                continue;
            }
            if let RData::CNAME(cname) = &record.data {
                let mut target = cname.0.clone();
                target.set_fqdn(true);
                next_cname = Some((target.to_lowercase(), record.ttl));
                break;
            }
        }
        let Some((target, ttl)) = next_cname else {
            return (min_ttl, false);
        };
        min_ttl = Some(min_ttl.map_or(ttl, |prev| prev.min(ttl)));
        *hops = hops.saturating_add(1);
        if *hops > MAX_CNAME_HOPS || visited.contains(&target) {
            return (min_ttl, true);
        }
        visited.push(target.clone());
        current = target;
    }
}

/// Caps `chain_deadline` by `now + ttl`, returning `true` only if the
/// resulting absolute expiry is strictly in the future relative to `now`.
fn cap_chain_deadline(chain_deadline: &mut Option<Instant>, now: Instant, ttl: Duration) -> bool {
    let Some(exp) = now.checked_add(ttl) else {
        *chain_deadline = Some(now);
        return false;
    };
    let next = match *chain_deadline {
        Some(prev) => prev.min(exp),
        None => exp,
    };
    *chain_deadline = Some(next);
    now < next
}

/// Returns `true` if `host` ends in a numeric label under the WHATWG URL
/// "ends in a number" rule (ignoring at most one trailing `.`).
///
/// Hosts that end in a number must parse as a canonical dotted-quad
/// [`Ipv4Addr`]; all other forms (`127.1`, `0x7f.0.0.1`, `2130706433`,
/// `1.2.3.4.5`, `127.0.0.1.`, `0x`, `0177.0.0.1`) are rejected immediately
/// with [`io::ErrorKind::InvalidInput`] without touching `/etc/hosts` or DNS.
fn host_ends_in_number(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    let last_label = match trimmed.rsplit_once('.') {
        Some((_, last)) => last,
        None => trimmed,
    };
    if last_label.is_empty() {
        return false;
    }
    if last_label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex_part) = last_label
        .strip_prefix("0x")
        .or_else(|| last_label.strip_prefix("0X"))
    {
        return hex_part.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

/// Returns `true` if `host` is `localhost` or any valid `*.localhost`
/// subdomain (with optional single trailing `.`, case-insensitive) per
/// RFC 6761 §6.3.
fn is_rfc6761_localhost(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let suffix_len = b".localhost".len();
    let bytes = trimmed.as_bytes();
    if bytes.len() <= suffix_len
        || !bytes[bytes.len() - suffix_len..].eq_ignore_ascii_case(b".localhost")
    {
        return false;
    }
    let (prefix, _) = trimmed.split_at(bytes.len() - suffix_len);
    if prefix.is_empty()
        || prefix.starts_with('.')
        || prefix.ends_with('.')
        || prefix.contains("..")
        || prefix.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
    {
        return false;
    }
    Name::from_str_relaxed(trimmed).is_ok()
}

/// Expands `host` into ordered FQDN search candidates honoring `ndots` and
/// `search` domains, deduplicated while preserving search priority.
fn build_search_candidates(
    host: &str,
    search: &[Name],
    ndots: u8,
) -> io::Result<(Name, Vec<Name>)> {
    if host.is_empty()
        || host == "."
        || host.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        || host_ends_in_number(host)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid hostname",
        ));
    }

    if host.ends_with('.') {
        let mut fqdn = Name::from_str_relaxed(host)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        fqdn.set_fqdn(true);
        return Ok((fqdn.clone(), vec![fqdn]));
    }

    let base = Name::from_str_relaxed(host)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
    let mut root_name = base.clone();
    root_name.set_fqdn(true);

    let mut search_names = Vec::with_capacity(search.len());
    for domain in search {
        if let Ok(mut appended) = base.clone().append_domain(domain) {
            appended.set_fqdn(true);
            search_names.push(appended);
        }
    }

    let dot_count = host.bytes().filter(|&b| b == b'.').count();
    let mut raw_candidates = Vec::with_capacity(search_names.len() + 1);
    if dot_count >= usize::from(ndots) {
        raw_candidates.push(root_name.clone());
        raw_candidates.extend(search_names);
    } else {
        raw_candidates.extend(search_names);
        raw_candidates.push(root_name.clone());
    }

    let mut candidates = Vec::with_capacity(raw_candidates.len());
    for cand in raw_candidates {
        if !candidates.contains(&cand) {
            candidates.push(cand);
        }
    }
    Ok((root_name, candidates))
}

fn connect_target(nameserver: SocketAddr) -> SocketAddr {
    match nameserver {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, v6.port(), 0, 0))
        }
        other => other,
    }
}

fn bind_connected_udp(nameserver: SocketAddr) -> io::Result<UdpSocket> {
    let target = connect_target(nameserver);
    let (domain, bind_addr) = match target {
        SocketAddr::V4(_) => (
            Domain::IPV4,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        ),
        SocketAddr::V6(_) => (
            Domain::IPV6,
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
        ),
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.bind(&SockAddr::from(bind_addr))?;
    sock.connect(&SockAddr::from(target))?;
    Ok(UdpSocket::from_connected(sock))
}

async fn acquire_socket_permit(
    sem: &Rc<Semaphore>,
    deadline: Instant,
) -> io::Result<crate::sync::StaticPermit> {
    with_deadline(deadline, async {
        sem.acquire_static_permit(1)
            .await
            .map_err(glommio_err_to_io)
    })
    .await
}

#[cfg(test)]
thread_local! {
    static UDP_REJECTED_PACKETS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum UdpOutcome {
    Message(Message),
    Truncated,
}

async fn exchange_udp_once(
    nameserver: SocketAddr,
    wire_query: &[u8],
    txid: u16,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
) -> io::Result<UdpOutcome> {
    let socket = bind_connected_udp(nameserver)?;
    with_deadline(deadline, async {
        socket.send(wire_query).await.map_err(glommio_err_to_io)
    })
    .await?;

    let mut buf = vec![0u8; UDP_RECV_BUF_SIZE];
    let mut rejected = 0usize;
    loop {
        if Instant::now() >= deadline {
            return Err(dns_timeout_error());
        }
        let (n, truncated) = with_deadline(deadline, async {
            socket
                .recv_with_trunc(&mut buf)
                .await
                .map_err(glommio_err_to_io)
        })
        .await?;

        if truncated {
            if is_matching_truncated_header(&buf[..n], txid) {
                return Ok(UdpOutcome::Truncated);
            }
        } else if let Some(msg) = validate_response(&buf[..n], txid, qname, qtype) {
            return Ok(UdpOutcome::Message(msg));
        }

        rejected = rejected.saturating_add(1);
        #[cfg(test)]
        UDP_REJECTED_PACKETS.with(|counter| counter.set(counter.get().saturating_add(1)));
        if rejected.is_multiple_of(UDP_REJECT_YIELD_INTERVAL) {
            futures_lite::future::yield_now().await;
        } else {
            crate::yield_if_needed().await;
        }
    }
}

async fn exchange_tcp_once(
    nameserver: SocketAddr,
    wire_query: &[u8],
    txid: u16,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
) -> io::Result<Message> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(dns_timeout_error());
    };
    if remaining.is_zero() {
        return Err(dns_timeout_error());
    }
    let query_len = u16::try_from(wire_query.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "DNS query exceeds 65535 bytes")
    })?;

    let mut stream = TcpConnector::new()
        .nodelay(true)
        .timeout(Some(remaining))
        .connect(connect_target(nameserver))
        .await
        .map_err(|err| {
            let io_err = glommio_err_to_io(err);
            if io_err.kind() == io::ErrorKind::TimedOut {
                dns_timeout_error()
            } else {
                io_err
            }
        })?;

    let mut framed = Vec::with_capacity(2 + wire_query.len());
    framed.extend_from_slice(&query_len.to_be_bytes());
    framed.extend_from_slice(wire_query);

    with_deadline(deadline, stream.write_all(&framed)).await?;

    let mut len_buf = [0u8; 2];
    with_deadline(deadline, stream.read_exact(&mut len_buf)).await?;
    let resp_len = u16::from_be_bytes(len_buf) as usize;
    if resp_len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty TCP DNS response",
        ));
    }
    let mut resp_buf = vec![0u8; resp_len];
    with_deadline(deadline, stream.read_exact(&mut resp_buf)).await?;

    let msg = validate_response(&resp_buf, txid, qname, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid TCP DNS response"))?;
    if msg.metadata.truncation {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated TCP DNS response",
        ));
    }
    Ok(msg)
}

/// Returns `true` when an upstream server rejects an EDNS0 query with
/// `FORMERR` or extended RCODE 16 (`BADVERS` / `BADSIG` share wire code 16,
/// and `hickory-proto` decodes 16 as [`ResponseCode::BADSIG`]).
fn is_edns_rejected(rcode: ResponseCode) -> bool {
    matches!(
        rcode,
        ResponseCode::FormErr | ResponseCode::BADVERS | ResponseCode::BADSIG
    ) || u16::from(rcode) == 16
}

fn next_txid_weak(resolver: &Weak<RefCell<ShardDnsResolver>>) -> io::Result<u16> {
    let resolver = resolver
        .upgrade()
        .ok_or_else(|| io::Error::other("DNS resolver shut down"))?;
    let txid = resolver.borrow_mut().next_txid();
    Ok(txid)
}

async fn exchange_tcp_with_edns_fallback(
    resolver: &Weak<RefCell<ShardDnsResolver>>,
    nameserver: SocketAddr,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
) -> io::Result<Message> {
    let txid = next_txid_weak(resolver)?;
    let wire_edns = build_query_wire(txid, qname, qtype, true)?;
    let msg = exchange_tcp_once(nameserver, &wire_edns, txid, qname, qtype, deadline).await?;
    if is_edns_rejected(msg.metadata.response_code) {
        let plain_txid = next_txid_weak(resolver)?;
        let wire_plain = build_query_wire(plain_txid, qname, qtype, false)?;
        return exchange_tcp_once(nameserver, &wire_plain, plain_txid, qname, qtype, deadline)
            .await;
    }
    Ok(msg)
}

async fn exchange_nameserver(
    resolver: &Weak<RefCell<ShardDnsResolver>>,
    nameserver: SocketAddr,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
    use_vc: bool,
) -> io::Result<Message> {
    if use_vc {
        let msg =
            exchange_tcp_with_edns_fallback(resolver, nameserver, qname, qtype, deadline).await?;
        return check_definitive_rcode(nameserver, msg);
    }

    let txid = next_txid_weak(resolver)?;
    let wire_edns = build_query_wire(txid, qname, qtype, true)?;
    let msg = match exchange_udp_once(nameserver, &wire_edns, txid, qname, qtype, deadline).await? {
        UdpOutcome::Truncated => {
            let msg = exchange_tcp_with_edns_fallback(resolver, nameserver, qname, qtype, deadline)
                .await?;
            return check_definitive_rcode(nameserver, msg);
        }
        UdpOutcome::Message(msg) => msg,
    };

    if is_edns_rejected(msg.metadata.response_code) {
        let plain_txid = next_txid_weak(resolver)?;
        let wire_plain = build_query_wire(plain_txid, qname, qtype, false)?;
        let plain_msg =
            match exchange_udp_once(nameserver, &wire_plain, plain_txid, qname, qtype, deadline)
                .await?
            {
                UdpOutcome::Truncated => {
                    let tcp_txid = next_txid_weak(resolver)?;
                    let tcp_wire = build_query_wire(tcp_txid, qname, qtype, false)?;
                    exchange_tcp_once(nameserver, &tcp_wire, tcp_txid, qname, qtype, deadline)
                        .await?
                }
                UdpOutcome::Message(mut m) => {
                    if m.metadata.truncation {
                        let tcp_txid = next_txid_weak(resolver)?;
                        let tcp_wire = build_query_wire(tcp_txid, qname, qtype, false)?;
                        m = exchange_tcp_once(
                            nameserver, &tcp_wire, tcp_txid, qname, qtype, deadline,
                        )
                        .await?;
                    }
                    m
                }
            };
        return check_definitive_rcode(nameserver, plain_msg);
    }

    if msg.metadata.truncation {
        let tcp_msg =
            exchange_tcp_with_edns_fallback(resolver, nameserver, qname, qtype, deadline).await?;
        return check_definitive_rcode(nameserver, tcp_msg);
    }

    check_definitive_rcode(nameserver, msg)
}

fn check_definitive_rcode(nameserver: SocketAddr, msg: Message) -> io::Result<Message> {
    match msg.metadata.response_code {
        ResponseCode::NoError | ResponseCode::NXDomain => Ok(msg),
        rcode => Err(dns_server_failure_error(nameserver, u16::from(rcode))),
    }
}

fn record_resolution_budget(cfg: &EffectiveConfig) -> Duration {
    let ns_count = cfg.nameservers.len().max(1);
    let total_tries = cfg.attempts.saturating_mul(ns_count);
    let multiplier = u32::try_from(total_tries).unwrap_or(u32::MAX);
    cfg.timeout
        .saturating_mul(multiplier)
        .min(MAX_TOTAL_DNS_BUDGET)
}

fn deadline_after(now: Instant, budget: Duration) -> Instant {
    now.checked_add(budget)
        .unwrap_or_else(|| now + MAX_TOTAL_DNS_BUDGET)
}

async fn exchange_across_nameservers(
    resolver: &Weak<RefCell<ShardDnsResolver>>,
    socket_permits: &Rc<Semaphore>,
    cfg: &EffectiveConfig,
    qname: &Name,
    qtype: RecordType,
    resolution_deadline: Instant,
) -> io::Result<Message> {
    if cfg.nameservers.is_empty() {
        return Err(dns_no_nameservers_error());
    }
    let mut last_err = None;
    for _ in 0..cfg.attempts {
        for &ns in &cfg.nameservers {
            loop {
                if Instant::now() >= resolution_deadline {
                    return Err(last_err.unwrap_or_else(dns_timeout_error));
                }
                let permit = match acquire_socket_permit(socket_permits, resolution_deadline).await
                {
                    Ok(permit) => permit,
                    Err(err) => return Err(last_err.unwrap_or(err)),
                };
                let now = Instant::now();
                if now >= resolution_deadline {
                    drop(permit);
                    return Err(last_err.unwrap_or_else(dns_timeout_error));
                }
                let exchange_deadline = now
                    .checked_add(cfg.timeout)
                    .map_or(resolution_deadline, |d| d.min(resolution_deadline));
                let res =
                    exchange_nameserver(resolver, ns, qname, qtype, exchange_deadline, cfg.use_vc)
                        .await;
                drop(permit);
                match res {
                    Ok(msg) => return Ok(msg),
                    Err(err) if is_resource_exhausted_io(&err) => {
                        let now = Instant::now();
                        let Some(rem) = resolution_deadline.checked_duration_since(now) else {
                            return Err(err);
                        };
                        if rem <= DNS_RESOURCE_EXHAUSTED_BACKOFF {
                            return Err(err);
                        }
                        last_err = Some(err);
                        Timer::new(DNS_RESOURCE_EXHAUSTED_BACKOFF).await;
                    }
                    Err(err) => {
                        last_err = Some(wrap_nameserver_transport_error(ns, err));
                        break;
                    }
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(dns_timeout_error))
}

async fn resolve_record_type_uncached(
    resolver: Weak<RefCell<ShardDnsResolver>>,
    socket_permits: Rc<Semaphore>,
    cfg: Rc<EffectiveConfig>,
    initial_key: CacheKey,
    qtype: RecordType,
) -> io::Result<CachedOutcome> {
    let resolution_deadline = deadline_after(Instant::now(), record_resolution_budget(&cfg));
    let mut current_name = initial_key.name.clone();
    let mut visited = Vec::with_capacity(4);
    let mut hops = 0usize;
    let mut chain_deadline: Option<Instant> = None;

    loop {
        if Instant::now() >= resolution_deadline {
            return Err(dns_timeout_error());
        }

        if current_name != initial_key.name {
            let hop_key = CacheKey::new(&current_name, qtype);
            let now = Instant::now();
            let cached_hop = resolver
                .upgrade()
                .and_then(|r| r.borrow_mut().cache_get(cfg.epoch, &hop_key, now));
            if let Some((cached, cached_expires_at, cached_hops)) = cached_hop {
                let total_hops = hops.saturating_add(usize::from(cached_hops));
                if total_hops > MAX_CNAME_HOPS {
                    return Ok(CachedOutcome::NoData);
                }
                let final_deadline = match chain_deadline {
                    Some(dl) => dl.min(cached_expires_at),
                    None => cached_expires_at,
                };
                if now < final_deadline {
                    if let Some(r) = resolver.upgrade() {
                        r.borrow_mut().cache_insert_until(
                            cfg.epoch,
                            initial_key,
                            cached.clone(),
                            final_deadline,
                            total_hops as u8,
                            now,
                        );
                    }
                }
                return Ok(cached);
            }
        }

        let msg = exchange_across_nameservers(
            &resolver,
            &socket_permits,
            &cfg,
            &current_name,
            qtype,
            resolution_deadline,
        )
        .await?;
        let now = Instant::now();

        match msg.metadata.response_code {
            ResponseCode::NXDomain => {
                let (cname_ttl, hit_limit_or_loop) =
                    extract_nxdomain_cname_ttl(&msg, &current_name, &mut visited, &mut hops);
                if let Some(ttl_secs) = cname_ttl {
                    cap_chain_deadline(&mut chain_deadline, now, clamp_positive_ttl(ttl_secs));
                }
                let neg_ttl = extract_negative_ttl(&msg);
                if !hit_limit_or_loop
                    && hops <= MAX_CNAME_HOPS
                    && cap_chain_deadline(&mut chain_deadline, now, neg_ttl)
                {
                    if let (Some(expires_at), Some(r)) = (chain_deadline, resolver.upgrade()) {
                        r.borrow_mut().cache_insert_until(
                            cfg.epoch,
                            initial_key,
                            CachedOutcome::NxDomain,
                            expires_at,
                            hops as u8,
                            now,
                        );
                    }
                }
                return Ok(CachedOutcome::NxDomain);
            }
            ResponseCode::NoError => {
                match extract_answer_ips(&msg, &current_name, qtype, &mut visited, &mut hops) {
                    AnswerExtraction::Records { ips, min_ttl } => {
                        let outcome = CachedOutcome::Records(ips);
                        let ttl = clamp_positive_ttl(min_ttl);
                        if hops <= MAX_CNAME_HOPS
                            && cap_chain_deadline(&mut chain_deadline, now, ttl)
                        {
                            if let (Some(expires_at), Some(r)) =
                                (chain_deadline, resolver.upgrade())
                            {
                                r.borrow_mut().cache_insert_until(
                                    cfg.epoch,
                                    initial_key,
                                    outcome.clone(),
                                    expires_at,
                                    hops as u8,
                                    now,
                                );
                            }
                        }
                        return Ok(outcome);
                    }
                    AnswerExtraction::FollowCname { target, min_ttl } => {
                        let hop_ttl = clamp_positive_ttl(min_ttl);
                        cap_chain_deadline(&mut chain_deadline, now, hop_ttl);
                        if has_soa_authority(&msg) {
                            let neg_ttl = extract_negative_ttl(&msg);
                            if hops <= MAX_CNAME_HOPS
                                && cap_chain_deadline(&mut chain_deadline, now, neg_ttl)
                            {
                                if let (Some(expires_at), Some(r)) =
                                    (chain_deadline, resolver.upgrade())
                                {
                                    r.borrow_mut().cache_insert_until(
                                        cfg.epoch,
                                        initial_key,
                                        CachedOutcome::NoData,
                                        expires_at,
                                        hops as u8,
                                        now,
                                    );
                                }
                            }
                            return Ok(CachedOutcome::NoData);
                        }
                        if hops > MAX_CNAME_HOPS {
                            return Ok(CachedOutcome::NoData);
                        }
                        current_name = target;
                    }
                    AnswerExtraction::NoData => {
                        let neg_ttl = extract_negative_ttl(&msg);
                        if hops <= MAX_CNAME_HOPS
                            && cap_chain_deadline(&mut chain_deadline, now, neg_ttl)
                        {
                            if let (Some(expires_at), Some(r)) =
                                (chain_deadline, resolver.upgrade())
                            {
                                r.borrow_mut().cache_insert_until(
                                    cfg.epoch,
                                    initial_key,
                                    CachedOutcome::NoData,
                                    expires_at,
                                    hops as u8,
                                    now,
                                );
                            }
                        }
                        return Ok(CachedOutcome::NoData);
                    }
                    AnswerExtraction::CnameLimitOrLoop => {
                        return Ok(CachedOutcome::NoData);
                    }
                }
            }
            _ => unreachable!("check_definitive_rcode filters non-NoError/NXDomain responses"),
        }
    }
}

async fn resolve_record_type(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    cfg: &Rc<EffectiveConfig>,
    qname: &Name,
    qtype: RecordType,
) -> io::Result<CachedOutcome> {
    enum QueryAction {
        Hit(CachedOutcome),
        Join(QueryInFlightSlot),
        Start(QueryInFlightSlot, Rc<Semaphore>),
    }

    let initial_key = CacheKey::new(qname, qtype);
    let in_flight_key = InFlightKey {
        cache_key: initial_key.clone(),
        epoch: cfg.epoch,
    };

    let action = {
        let mut res = resolver.borrow_mut();
        if let Some((cached, _, _)) = res.cache_get(cfg.epoch, &initial_key, Instant::now()) {
            QueryAction::Hit(cached)
        } else if cfg.nameservers.is_empty() {
            return Err(dns_no_nameservers_error());
        } else if let Some(existing) = res.in_flight.get(&in_flight_key) {
            QueryAction::Join(Rc::clone(existing))
        } else {
            let slot = Rc::new(RefCell::new(InFlightState::new_with_one_waiter()));
            let permits = res.socket_permits();
            res.in_flight
                .insert(in_flight_key.clone(), Rc::clone(&slot));
            QueryAction::Start(slot, permits)
        }
    };

    let slot = match action {
        QueryAction::Hit(cached) => return Ok(cached),
        QueryAction::Join(slot) => {
            slot.borrow_mut().active_waiters += 1;
            slot
        }
        QueryAction::Start(slot, socket_permits) => {
            let resolver_weak = Rc::downgrade(resolver);
            let slot_for_driver = Rc::clone(&slot);
            let driver_key = in_flight_key.clone();
            let cfg_clone = Rc::clone(cfg);
            let task = crate::spawn_local_into(
                async move {
                    let guard = InFlightDriverGuard {
                        resolver: Weak::clone(&resolver_weak),
                        target: InFlightTarget::Query(driver_key),
                        slot: slot_for_driver,
                        completed: false,
                    };
                    let res = resolve_record_type_uncached(
                        resolver_weak,
                        socket_permits,
                        cfg_clone,
                        initial_key,
                        qtype,
                    )
                    .await;
                    guard.complete(res);
                },
                TaskQueueHandle::default(),
            )
            .expect("default task queue always exists");

            let cancel_now = {
                let mut state = slot.borrow_mut();
                if matches!(state.outcome, InFlightOutcome::Pending) && state.active_waiters > 0 {
                    state.driver = Some(task);
                    None
                } else {
                    Some(task)
                }
            };
            if let Some(task) = cancel_now {
                task.cancel_in_place();
                drop(task);
            }
            slot
        }
    };

    let waiter = InFlightWaiter {
        resolver: Rc::downgrade(resolver),
        target: InFlightTarget::Query(in_flight_key),
        slot,
        waiter_id: None,
        clone_value: clone_cached_result,
        done: false,
    };
    match waiter.await {
        Some(res) => res,
        None => Err(io::Error::other("DNS query task aborted")),
    }
}

enum CandidateOutcome {
    Found(Vec<IpAddr>),
    NotFound,
    Error(io::Error),
}

async fn resolve_candidate(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    cfg: &Rc<EffectiveConfig>,
    candidate: &Name,
) -> CandidateOutcome {
    if cfg.no_aaaa {
        return match resolve_record_type(resolver, cfg, candidate, RecordType::A).await {
            Ok(CachedOutcome::Records(ips)) if !ips.is_empty() => CandidateOutcome::Found(ips),
            Ok(_) => CandidateOutcome::NotFound,
            Err(err) => CandidateOutcome::Error(err),
        };
    }

    let (res_a, res_aaaa) = zip(
        resolve_record_type(resolver, cfg, candidate, RecordType::A),
        resolve_record_type(resolver, cfg, candidate, RecordType::AAAA),
    )
    .await;

    let mut ips = Vec::new();
    let mut first_err = None;

    match res_aaaa {
        Ok(CachedOutcome::Records(v6s)) => ips.extend(v6s),
        Ok(CachedOutcome::NoData | CachedOutcome::NxDomain) => {}
        Err(err) => {
            first_err = Some(err);
        }
    }

    match res_a {
        Ok(CachedOutcome::Records(v4s)) => ips.extend(v4s),
        Ok(CachedOutcome::NoData | CachedOutcome::NxDomain) => {}
        Err(err) => {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }

    if !ips.is_empty() {
        return CandidateOutcome::Found(ips);
    }
    if let Some(err) = first_err {
        return CandidateOutcome::Error(err);
    }
    CandidateOutcome::NotFound
}

/// Prepared plan for connecting to a hostname via [`TcpConnector`] with
/// RFC 8305 §3 incremental `AAAA`/`A` resolution.
pub(crate) enum HostnameConnectPlan {
    Immediate(ResolvedAddrs),
    Network {
        resolver: Rc<RefCell<ShardDnsResolver>>,
        cfg: Rc<EffectiveConfig>,
        root_name: Name,
        candidates: Vec<Name>,
        host: String,
        port: u16,
    },
}

pub(crate) async fn prepare_hostname_connect(
    host: String,
    port: u16,
) -> io::Result<HostnameConnectPlan> {
    let resolver = crate::executor::try_dns_resolver()
        .ok_or_else(|| io::Error::other("DNS resolution requires an active LocalExecutor"))?;

    let cfg = prepare_lookup(&resolver, Instant::now()).await;
    if cfg.timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "DNS query timeout must be non-zero",
        ));
    }

    let (root_name, candidates) = build_search_candidates(&host, &cfg.search, cfg.ndots)?;

    if let Some(addrs) = cfg.lookup_hosts(&root_name, port) {
        return Ok(HostnameConnectPlan::Immediate(addrs));
    }

    Ok(HostnameConnectPlan::Network {
        resolver,
        cfg,
        root_name,
        candidates,
        host,
        port,
    })
}

pub(crate) async fn resolve_candidate_family(
    resolver: Rc<RefCell<ShardDnsResolver>>,
    cfg: Rc<EffectiveConfig>,
    candidate: Name,
    ipv6: bool,
) -> io::Result<Vec<IpAddr>> {
    let qtype = if ipv6 {
        RecordType::AAAA
    } else {
        RecordType::A
    };
    match resolve_record_type(&resolver, &cfg, &candidate, qtype).await? {
        CachedOutcome::Records(ips) => Ok(ips),
        CachedOutcome::NoData | CachedOutcome::NxDomain => Ok(Vec::new()),
    }
}

pub(crate) async fn resolve_hostname_async(host: String, port: u16) -> io::Result<ResolvedAddrs> {
    let plan = prepare_hostname_connect(host, port).await?;
    let HostnameConnectPlan::Network {
        resolver,
        cfg,
        root_name,
        candidates,
        host: _host,
        port,
    } = plan
    else {
        let HostnameConnectPlan::Immediate(addrs) = plan else {
            unreachable!();
        };
        return Ok(addrs);
    };

    let search_multiplier = candidates.len().clamp(1, MAX_SEARCH_BUDGET_MULTIPLIER) as u32;
    let lookup_budget = record_resolution_budget(&cfg)
        .saturating_mul(search_multiplier)
        .min(MAX_TOTAL_DNS_BUDGET);
    let lookup_deadline = deadline_after(Instant::now(), lookup_budget);

    let mut remembered_err: Option<io::Error> = None;
    for candidate in &candidates {
        if candidate != &root_name {
            if let Some(addrs) = cfg.lookup_hosts(candidate, port) {
                return Ok(addrs);
            }
        }

        let outcome = match with_deadline(lookup_deadline, async {
            Ok(resolve_candidate(&resolver, &cfg, candidate).await)
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(timeout_err) => {
                return Err(remembered_err.unwrap_or(timeout_err));
            }
        };

        match outcome {
            CandidateOutcome::Found(ips) => {
                let addrs: Vec<SocketAddr> = ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                return Ok(ResolvedAddrs::from_vec(addrs));
            }
            CandidateOutcome::NotFound => continue,
            CandidateOutcome::Error(err) => {
                if err.get_ref().and_then(|e| e.downcast_ref::<DnsError>())
                    == Some(&DnsError::NoNameservers)
                {
                    return Err(err);
                }
                if remembered_err.is_none() {
                    remembered_err = Some(err);
                }
                if Instant::now() >= lookup_deadline {
                    break;
                }
            }
        }
    }

    if let Some(err) = remembered_err {
        return Err(err);
    }

    Err(dns_no_records_error())
}

/// Resolved socket addresses returned by [`lookup_host`] and consumed by
/// [`crate::net::TcpStream::connect`].
///
/// Uses inline representations for empty, single, and small (`<= 4`) slice
/// inputs so IP literals and small address slices perform zero heap
/// allocations.
#[derive(Debug)]
#[doc(hidden)]
pub enum ResolvedAddrs {
    Empty,
    One(Option<SocketAddr>),
    Small(smallvec::IntoIter<[SocketAddr; 4]>),
    Many(std::vec::IntoIter<SocketAddr>),
}

/// Classification used by TCP connect paths to bypass multi-address racing
/// completely when resolution yields zero or one address.
pub(crate) enum SingleOrMany {
    Empty,
    One(SocketAddr),
    Many(SmallVec<[SocketAddr; 4]>),
}

impl ResolvedAddrs {
    pub(crate) fn from_slice(addrs: &[SocketAddr]) -> Self {
        match addrs {
            [] => Self::Empty,
            [one] => Self::One(Some(*one)),
            slice if slice.len() <= 4 => Self::Small(SmallVec::from_slice(slice).into_iter()),
            slice => Self::Many(Vec::from(slice).into_iter()),
        }
    }

    pub(crate) fn from_vec(mut addrs: Vec<SocketAddr>) -> Self {
        match addrs.len() {
            0 => Self::Empty,
            1 => Self::One(addrs.pop()),
            _ => Self::Many(addrs.into_iter()),
        }
    }

    pub(crate) fn into_single_or_many(self) -> SingleOrMany {
        match self {
            Self::Empty => SingleOrMany::Empty,
            Self::One(Some(addr)) => SingleOrMany::One(addr),
            Self::One(None) => SingleOrMany::Empty,
            Self::Small(mut iter) => match iter.len() {
                0 => SingleOrMany::Empty,
                1 => SingleOrMany::One(iter.next().unwrap()),
                _ => SingleOrMany::Many(iter.collect()),
            },
            Self::Many(mut iter) => match iter.len() {
                0 => SingleOrMany::Empty,
                1 => SingleOrMany::One(iter.next().unwrap()),
                _ => SingleOrMany::Many(iter.collect()),
            },
        }
    }
}

impl Iterator for ResolvedAddrs {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(opt) => opt.take(),
            Self::Small(iter) => iter.next(),
            Self::Many(iter) => iter.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Empty => (0, Some(0)),
            Self::One(opt) => {
                let len = usize::from(opt.is_some());
                (len, Some(len))
            }
            Self::Small(iter) => iter.size_hint(),
            Self::Many(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for ResolvedAddrs {}

impl DoubleEndedIterator for ResolvedAddrs {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(opt) => opt.take(),
            Self::Small(iter) => iter.next_back(),
            Self::Many(iter) => iter.next_back(),
        }
    }
}

impl FusedIterator for ResolvedAddrs {}

enum ResolveState {
    Ready(Option<io::Result<ResolvedAddrs>>),
    Hostname(Option<(String, u16)>),
    Async(Pin<Box<dyn Future<Output = io::Result<ResolvedAddrs>>>>),
    Done,
}

/// Immediate vs hostname target extracted from [`ResolveFuture`] so
/// [`TcpConnector`] can drive RFC 8305 §3 incremental `AAAA`/`A` resolution
/// for hostnames without extra overhead on IP literals or address slices.
pub(crate) enum ConnectTarget {
    Ready(io::Result<ResolvedAddrs>),
    Hostname { host: String, port: u16 },
}

/// Future returned internally by [`ToSocketAddrs`] resolution.
#[doc(hidden)]
pub struct ResolveFuture {
    state: ResolveState,
}

impl fmt::Debug for ResolveFuture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolveFuture").finish_non_exhaustive()
    }
}

impl ResolveFuture {
    pub(crate) fn into_connect_target(self) -> ConnectTarget {
        match self.state {
            ResolveState::Ready(Some(res)) => ConnectTarget::Ready(res),
            ResolveState::Hostname(Some((host, port))) => ConnectTarget::Hostname { host, port },
            _ => unreachable!("ResolveFuture::into_connect_target called after polling"),
        }
    }

    fn ready_ok(addrs: ResolvedAddrs) -> Self {
        Self {
            state: ResolveState::Ready(Some(Ok(addrs))),
        }
    }

    fn ready_one(addr: SocketAddr) -> Self {
        Self::ready_ok(ResolvedAddrs::One(Some(addr)))
    }

    fn ready_err(err: io::Error) -> Self {
        Self {
            state: ResolveState::Ready(Some(Err(err))),
        }
    }

    /// Synchronously resolves `"host:port"` when it is an IPv4, IPv6, or scoped
    /// IPv6 literal (`"[fe80::1%lo]:8080"`), rejects malformed syntax, portless
    /// IPv6 strings, or interior NUL bytes immediately, and otherwise runs
    /// native asynchronous DNS resolution on the active executor.
    fn resolve_str(s: &str) -> Self {
        if let Ok(addr) = s.parse::<SocketAddr>() {
            return Self::ready_one(addr);
        }
        let Some((host, port_str)) = s.rsplit_once(':') else {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        };
        let Ok(port) = port_str.parse::<u16>() else {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid port value",
            ));
        };
        if host.starts_with('[') || host.ends_with(']') {
            let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) else {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            };
            if inner.contains('[') || inner.contains(']') {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            }
            let (addr_part, zone_opt) = match inner.split_once('%') {
                Some((addr, zone)) => {
                    if zone.is_empty() || zone.contains('%') {
                        return Self::ready_err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid socket address",
                        ));
                    }
                    (addr, Some(zone))
                }
                None => (inner, None),
            };
            let Ok(ip6) = addr_part.parse::<Ipv6Addr>() else {
                return Self::ready_err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid socket address",
                ));
            };
            let scope_id = match zone_opt {
                Some(zone) => match resolve_ipv6_scope_id(zone) {
                    Ok(idx) => idx,
                    Err(err) => return Self::ready_err(err),
                },
                None => 0,
            };
            return Self::ready_one(SocketAddr::V6(SocketAddrV6::new(ip6, port, 0, scope_id)));
        }
        if host.is_empty() || host.contains(':') {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        }
        Self::resolve_host_port(host, port)
    }

    /// Synchronously resolves `(host, port)` when `host` is an IPv4, IPv6,
    /// scoped IPv6 literal, or RFC 6761 `localhost` / `*.localhost` name,
    /// rejects empty strings, interior NUL bytes, or non-canonical numeric
    /// hosts (WHATWG "ends in a number" rule) immediately, and otherwise runs
    /// native asynchronous DNS resolution on the active executor.
    fn resolve_host_port(host: &str, port: u16) -> Self {
        if host.is_empty() {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        }
        if host.contains('\0') {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hostname contains interior NUL byte",
            ));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Self::ready_one(SocketAddr::new(ip, port));
        }
        if let Some((addr_part, zone)) = host.split_once('%') {
            if let Ok(ip6) = addr_part.parse::<Ipv6Addr>() {
                return match resolve_ipv6_scope_id(zone) {
                    Ok(scope_id) => {
                        Self::ready_one(SocketAddr::V6(SocketAddrV6::new(ip6, port, 0, scope_id)))
                    }
                    Err(err) => Self::ready_err(err),
                };
            }
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        }
        if host.contains(':') {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid socket address",
            ));
        }
        if host_ends_in_number(host) {
            return Self::ready_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid numeric IPv4 address",
            ));
        }
        if is_rfc6761_localhost(host) {
            let addrs = [
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
                SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0)),
            ];
            return Self::ready_ok(ResolvedAddrs::from_slice(&addrs));
        }
        Self {
            state: ResolveState::Hostname(Some((host.to_owned(), port))),
        }
    }
}

impl Future for ResolveFuture {
    type Output = io::Result<ResolvedAddrs>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                ResolveState::Ready(opt) => {
                    let out = opt.take().expect("ResolveFuture polled after completion");
                    this.state = ResolveState::Done;
                    return Poll::Ready(out);
                }
                ResolveState::Hostname(opt) => {
                    let (host, port) = opt.take().expect("ResolveFuture polled after completion");
                    this.state = ResolveState::Async(Box::pin(resolve_hostname_async(host, port)));
                }
                ResolveState::Async(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(res) => {
                        this.state = ResolveState::Done;
                        return Poll::Ready(res);
                    }
                },
                ResolveState::Done => panic!("ResolveFuture polled after completion"),
            }
        }
    }
}

pub(crate) mod sealed {
    //! Private sealing trait backing [`super::ToSocketAddrs`].

    use super::ResolveFuture;

    #[doc(hidden)]
    pub trait Sealed {
        fn resolve(&self) -> ResolveFuture;

        fn resolve_first(&self) -> ResolveFuture {
            self.resolve()
        }
    }
}

/// Converts or resolves a value asynchronously into one or more [`SocketAddr`]
/// values without blocking the executor thread.
///
/// This is the asynchronous counterpart to [`std::net::ToSocketAddrs`].
/// Concrete socket addresses, `(IpAddr, u16)` tuples, small address slices
/// (`<= 4` entries inline; slices with `> 4` entries allocate a `Vec`),
/// string IPv4/IPv6/scoped-IPv6 literals (such as `"127.0.0.1:8080"`,
/// `"[::1]:8080"`, or `"[fe80::1%lo]:8080"`), and RFC 6761 `localhost` /
/// `*.localhost` names resolve synchronously without performing filesystem or
/// network I/O. Other hostnames (such as `"example.com:443"` or
/// `("service.internal", 8080)`) are resolved natively on the calling
/// [`LocalExecutor`](crate::LocalExecutor)'s `io_uring` reactor using a
/// shard-local TTL cache configured via [`DnsConfig`], while `/etc/resolv.conf`
/// and `/etc/hosts` loading runs off the executor thread on the executor's
/// blocking thread pool.
///
/// Note that [`TcpListener::bind`](crate::net::TcpListener::bind),
/// [`TcpListenerBuilder::bind`](crate::net::TcpListenerBuilder::bind), and
/// [`UdpSocket::bind`](crate::net::UdpSocket::bind) still take
/// [`std::net::ToSocketAddrs`] and resolve hostnames synchronously through
/// glibc on the executor thread.
///
/// This trait is sealed and cannot be implemented outside `glommio`.
///
/// # Examples
///
/// ```
/// use glommio::{
///     net::{lookup_host, ToSocketAddrs},
///     LocalExecutor,
/// };
/// use std::net::SocketAddr;
///
/// async fn resolve_all<A: ToSocketAddrs>(addr: A) -> Vec<SocketAddr> {
///     lookup_host(addr).await.unwrap().collect()
/// }
///
/// let ex = LocalExecutor::default();
/// ex.run(async {
///     let addrs = resolve_all(("127.0.0.1", 8080)).await;
///     assert_eq!(addrs, vec!["127.0.0.1:8080".parse().unwrap()]);
/// });
/// ```
pub trait ToSocketAddrs: sealed::Sealed {}

impl<T: ToSocketAddrs + ?Sized> ToSocketAddrs for &T {}

impl<T: sealed::Sealed + ?Sized> sealed::Sealed for &T {
    fn resolve(&self) -> ResolveFuture {
        (**self).resolve()
    }

    fn resolve_first(&self) -> ResolveFuture {
        (**self).resolve_first()
    }
}

impl ToSocketAddrs for SocketAddr {}

impl sealed::Sealed for SocketAddr {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(*self)
    }
}

impl ToSocketAddrs for SocketAddrV4 {}

impl sealed::Sealed for SocketAddrV4 {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V4(*self))
    }
}

impl ToSocketAddrs for SocketAddrV6 {}

impl sealed::Sealed for SocketAddrV6 {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V6(*self))
    }
}

impl ToSocketAddrs for (IpAddr, u16) {}

impl sealed::Sealed for (IpAddr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::new(self.0, self.1))
    }
}

impl ToSocketAddrs for (Ipv4Addr, u16) {}

impl sealed::Sealed for (Ipv4Addr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V4(SocketAddrV4::new(self.0, self.1)))
    }
}

impl ToSocketAddrs for (Ipv6Addr, u16) {}

impl sealed::Sealed for (Ipv6Addr, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_one(SocketAddr::V6(SocketAddrV6::new(self.0, self.1, 0, 0)))
    }
}

impl ToSocketAddrs for &[SocketAddr] {}

impl sealed::Sealed for &[SocketAddr] {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::ready_ok(ResolvedAddrs::from_slice(self))
    }

    fn resolve_first(&self) -> ResolveFuture {
        match self.first().copied() {
            Some(addr) => ResolveFuture::ready_one(addr),
            None => ResolveFuture::ready_ok(ResolvedAddrs::Empty),
        }
    }
}

impl ToSocketAddrs for str {}

impl sealed::Sealed for str {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_str(self)
    }
}

impl ToSocketAddrs for String {}

impl sealed::Sealed for String {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_str(self.as_str())
    }
}

impl ToSocketAddrs for (&str, u16) {}

impl sealed::Sealed for (&str, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0, self.1)
    }
}

impl ToSocketAddrs for (String, u16) {}

impl sealed::Sealed for (String, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0.as_str(), self.1)
    }
}

impl ToSocketAddrs for (&String, u16) {}

impl sealed::Sealed for (&String, u16) {
    fn resolve(&self) -> ResolveFuture {
        ResolveFuture::resolve_host_port(self.0.as_str(), self.1)
    }
}

/// Resolves `addr` asynchronously into an iterator of [`SocketAddr`] values.
///
/// IP literals, typed socket addresses, scoped IPv6 literals, and RFC 6761
/// `localhost` / `*.localhost` names resolve immediately without filesystem or
/// network I/O. Other hostname lookups run natively on the calling
/// [`LocalExecutor`](crate::LocalExecutor)'s `io_uring` reactor using its
/// configured [`DnsConfig`] (loading `/etc/resolv.conf` and `/etc/hosts` off
/// the executor thread on the blocking thread pool when enabled).
///
/// # Examples
///
/// ```
/// use glommio::{net::lookup_host, LocalExecutor};
/// use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
///
/// let ex = LocalExecutor::default();
/// ex.run(async {
///     let addrs: Vec<SocketAddr> = lookup_host("127.0.0.1:8080").await.unwrap().collect();
///     assert_eq!(addrs, vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080))]);
/// });
/// ```
pub async fn lookup_host<A: ToSocketAddrs>(addr: A) -> Result<impl Iterator<Item = SocketAddr>> {
    Ok(addr.resolve().await?)
}

pub(crate) fn resolve_addrs<A: ToSocketAddrs>(addr: &A) -> ResolveFuture {
    addr.resolve()
}

pub(crate) fn resolve_first_addr<A: ToSocketAddrs>(addr: &A) -> ResolveFuture {
    addr.resolve_first()
}

#[cfg(test)]
mod tests {
    use super::{sealed::Sealed, *};
    use hickory_proto::rr::{
        rdata::{A, CNAME, SOA},
        Record,
    };

    /// Pure unit tests for IP literals, typed socket addresses, scoped IPv6
    /// literals, and malformed inputs resolving synchronously without an
    /// active executor or any network I/O. Runs cleanly under Miri.
    #[test]
    fn ip_literals_typed_addrs_and_scoped_ipv6_resolve_synchronously() {
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0));

        let check = |fut: ResolveFuture, expected: &[SocketAddr]| {
            let mut fut = fut;
            let got: Vec<_> = futures_lite::future::block_on(&mut fut).unwrap().collect();
            assert_eq!(got, expected);
        };

        check(v4.resolve(), &[v4]);
        check(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080).resolve(),
            &[v4],
        );
        check(
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0).resolve(),
            &[v6],
        );
        check((IpAddr::V4(Ipv4Addr::LOCALHOST), 8080).resolve(), &[v4]);
        check((Ipv4Addr::LOCALHOST, 8080).resolve(), &[v4]);
        check((Ipv6Addr::LOCALHOST, 8080).resolve(), &[v6]);
        check("127.0.0.1:8080".resolve(), &[v4]);
        check(String::from("127.0.0.1:8080").resolve(), &[v4]);
        check("[::1]:8080".resolve(), &[v6]);
        check(("127.0.0.1", 8080).resolve(), &[v4]);
        check(("::1", 8080).resolve(), &[v6]);
        check((String::from("127.0.0.1"), 8080).resolve(), &[v4]);
        let owned_host = String::from("::1");
        check((&owned_host, 8080).resolve(), &[v6]);
        let slice: &[SocketAddr] = &[v6, v4];
        check(slice.resolve(), &[v6, v4]);
        let large_slice: &[SocketAddr] = &[v4, v6, v4, v6, v4];
        check(large_slice.resolve(), &[v4, v6, v4, v6, v4]);
        let empty: &[SocketAddr] = &[];
        check(empty.resolve(), &[]);

        let expected_lo_idx = resolve_ipv6_scope_id("lo").unwrap();
        assert!(expected_lo_idx > 0);
        let expected_scoped = SocketAddr::V6(SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            8080,
            0,
            expected_lo_idx,
        ));
        check("[fe80::1%lo]:8080".resolve(), &[expected_scoped]);
        check(("fe80::1%lo", 8080).resolve(), &[expected_scoped]);
        let expected_num =
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 8080, 0, 7));
        check("[fe80::1%7]:8080".resolve(), &[expected_num]);
        check(("fe80::1%7", 8080).resolve(), &[expected_num]);
        let expected_zero =
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 8080, 0, 0));
        check("[fe80::1%0]:8080".resolve(), &[expected_zero]);
        check(("fe80::1%0", 8080).resolve(), &[expected_zero]);

        let bad_no_port = futures_lite::future::block_on("no port here".resolve()).unwrap_err();
        assert_eq!(bad_no_port.kind(), io::ErrorKind::InvalidInput);
        let bad_port = futures_lite::future::block_on("example.com:abc".resolve()).unwrap_err();
        assert_eq!(bad_port.kind(), io::ErrorKind::InvalidInput);
        let bad_nul = futures_lite::future::block_on(("bad\0host", 80).resolve()).unwrap_err();
        assert_eq!(bad_nul.kind(), io::ErrorKind::InvalidInput);
        let bad_scope_nul =
            futures_lite::future::block_on("[fe80::1%lo\0]:8080".resolve()).unwrap_err();
        assert_eq!(bad_scope_nul.kind(), io::ErrorKind::InvalidInput);
        let bad_scope_unknown =
            futures_lite::future::block_on("[fe80::1%nonexistent_if_xyz]:8080".resolve())
                .unwrap_err();
        assert_eq!(bad_scope_unknown.kind(), io::ErrorKind::InvalidInput);
        let bad_scope_unknown_tuple =
            futures_lite::future::block_on(("fe80::1%nonexistent_if_xyz", 8080).resolve())
                .unwrap_err();
        assert_eq!(bad_scope_unknown_tuple.kind(), io::ErrorKind::InvalidInput);

        for invalid in [
            "2001:db8::1:80",
            "::1",
            "fe80::1",
            ":80",
            "[localhost]:80",
            "[127.0.0.1]:80",
            "[fe80::1%]:8080",
            "[fe80::1%lo%extra]:8080",
            "[[::1]]:8080",
            "[::1:8080",
            "::1]:8080",
        ] {
            let err = futures_lite::future::block_on(invalid.resolve()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {invalid:?}, got {err:?}"
            );
        }
    }

    /// Regression: verifies `resolve_first_addr` returns inline
    /// `ResolvedAddrs::One` (zero `Vec` allocation) for `&[SocketAddr]` slices
    /// with more than 4 entries, forwards through `&T` references, and yields
    /// `ResolvedAddrs::Empty` for empty slices. Runs cleanly under Miri.
    #[test]
    fn resolve_first_addr_avoids_vec_alloc_for_large_slices() {
        let addrs: Vec<SocketAddr> = (0..10u16)
            .map(|i| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9000 + i)))
            .collect();
        let slice: &[SocketAddr] = &addrs;
        assert!(matches!(
            resolve_first_addr(&slice).into_connect_target(),
            ConnectTarget::Ready(Ok(ResolvedAddrs::One(Some(first)))) if first == addrs[0]
        ));
        let slice_ref: &&[SocketAddr] = &slice;
        assert!(matches!(
            resolve_first_addr(&slice_ref).into_connect_target(),
            ConnectTarget::Ready(Ok(ResolvedAddrs::One(Some(first)))) if first == addrs[0]
        ));
        let empty: &[SocketAddr] = &[];
        assert!(matches!(
            resolve_first_addr(&empty).into_connect_target(),
            ConnectTarget::Ready(Ok(ResolvedAddrs::Empty))
        ));
    }

    /// Pure unit tests for wire query encoding, RFC 5452 response validation
    /// (TXID, QR, OpCode, question mismatch), CNAME chasing with loop and
    /// hop-cap protection, and SOA negative TTL extraction. Miri-safe.
    #[test]
    fn wire_codec_validation_cname_chasing_and_negative_ttl() {
        let qname = Name::from_ascii("Example.TEST.").unwrap();
        let wire = build_query_wire(0x4242, &qname, RecordType::A, true).unwrap();
        let decoded_q = Message::from_vec(&wire).unwrap();
        assert_eq!(decoded_q.metadata.id, 0x4242);
        assert_eq!(decoded_q.metadata.message_type, MessageType::Query);
        assert!(decoded_q.metadata.recursion_desired);
        assert_eq!(
            decoded_q.edns.as_ref().map(Edns::max_payload),
            Some(EDNS_UDP_PAYLOAD_SIZE)
        );

        let mut resp = Message::response(0x4242, OpCode::Query);
        resp.add_query(Query::query(
            Name::from_ascii("example.test.").unwrap(),
            RecordType::A,
        ));
        resp.add_answer(Record::from_rdata(
            Name::from_ascii("example.test.").unwrap(),
            60,
            RData::CNAME(CNAME(Name::from_ascii("alias.test.").unwrap())),
        ));
        resp.add_answer(Record::from_rdata(
            Name::from_ascii("evil.test.").unwrap(),
            300,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 99))),
        ));
        resp.add_answer(Record::from_rdata(
            Name::from_ascii("alias.test.").unwrap(),
            25,
            RData::A(A(Ipv4Addr::new(198, 51, 100, 10))),
        ));
        let resp_bytes = resp.to_vec().unwrap();

        let validated = validate_response(&resp_bytes, 0x4242, &qname, RecordType::A).unwrap();
        let mut visited = Vec::new();
        let mut hops = 0;
        assert_eq!(
            extract_answer_ips(&validated, &qname, RecordType::A, &mut visited, &mut hops),
            AnswerExtraction::Records {
                ips: vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10))],
                min_ttl: 25,
            }
        );

        assert!(validate_response(&resp_bytes, 0x9999, &qname, RecordType::A).is_none());
        assert!(validate_response(&resp_bytes, 0x4242, &qname, RecordType::AAAA).is_none());
        assert!(validate_response(&wire, 0x4242, &qname, RecordType::A).is_none());

        let mut loop_resp = Message::response(0x1111, OpCode::Query);
        loop_resp.add_query(Query::query(
            Name::from_ascii("a.test.").unwrap(),
            RecordType::A,
        ));
        loop_resp.add_answer(Record::from_rdata(
            Name::from_ascii("a.test.").unwrap(),
            60,
            RData::CNAME(CNAME(Name::from_ascii("b.test.").unwrap())),
        ));
        loop_resp.add_answer(Record::from_rdata(
            Name::from_ascii("b.test.").unwrap(),
            60,
            RData::CNAME(CNAME(Name::from_ascii("a.test.").unwrap())),
        ));
        let mut loop_visited = Vec::new();
        let mut loop_hops = 0;
        assert_eq!(
            extract_answer_ips(
                &loop_resp,
                &Name::from_ascii("a.test.").unwrap(),
                RecordType::A,
                &mut loop_visited,
                &mut loop_hops
            ),
            AnswerExtraction::CnameLimitOrLoop
        );

        let mut nx = Message::error_msg(0x2222, OpCode::Query, ResponseCode::NXDomain);
        nx.add_answer(Record::from_rdata(
            Name::from_ascii("nx-alias.test.").unwrap(),
            3,
            RData::CNAME(CNAME(Name::from_ascii("nx-missing.test.").unwrap())),
        ));
        nx.add_answer(Record::from_rdata(
            Name::from_ascii("unrelated.test.").unwrap(),
            1,
            RData::CNAME(CNAME(Name::from_ascii("other.test.").unwrap())),
        ));
        nx.add_authority(Record::from_rdata(
            Name::from_ascii("test.").unwrap(),
            120,
            RData::SOA(SOA::new(
                Name::from_ascii("ns.test.").unwrap(),
                Name::from_ascii("hostmaster.test.").unwrap(),
                1,
                3600,
                600,
                86400,
                45,
            )),
        ));
        assert!(has_soa_authority(&nx));
        assert!(!has_soa_authority(&resp));
        assert_eq!(extract_negative_ttl(&nx), Duration::from_secs(45));
        let mut nx_visited = Vec::new();
        let mut nx_hops = 0;
        assert_eq!(
            extract_nxdomain_cname_ttl(
                &nx,
                &Name::from_ascii("nx-alias.test.").unwrap(),
                &mut nx_visited,
                &mut nx_hops
            ),
            (Some(3), false)
        );
        assert_eq!(nx_hops, 1);

        let t0 = Instant::now();
        let mut dl = None;
        assert!(cap_chain_deadline(&mut dl, t0, Duration::from_secs(2)));
        assert_eq!(dl, Some(t0 + Duration::from_secs(2)));
        assert!(cap_chain_deadline(
            &mut dl,
            t0 + Duration::from_secs(1),
            Duration::from_secs(60)
        ));
        assert_eq!(dl, Some(t0 + Duration::from_secs(2)));
        assert!(!cap_chain_deadline(
            &mut dl,
            t0 + Duration::from_secs(3),
            Duration::from_secs(60)
        ));
        let mut zero_dl = None;
        assert!(!cap_chain_deadline(&mut zero_dl, t0, Duration::ZERO));

        let mut badvers = Message::response(0x3333, OpCode::Query);
        badvers.metadata.response_code = ResponseCode::BADVERS;
        badvers.add_query(Query::query(
            Name::from_ascii("edns.test.").unwrap(),
            RecordType::A,
        ));
        badvers.set_edns(Edns::new());
        let badvers_wire = badvers.to_vec().unwrap();
        let badvers_decoded = Message::from_vec(&badvers_wire).unwrap();
        assert_eq!(u16::from(badvers_decoded.metadata.response_code), 16);
        assert!(is_edns_rejected(badvers_decoded.metadata.response_code));
        assert!(is_edns_rejected(ResponseCode::FormErr));
        assert!(is_edns_rejected(ResponseCode::BADVERS));
        assert!(is_edns_rejected(ResponseCode::BADSIG));
        assert!(!is_edns_rejected(ResponseCode::NoError));
        assert!(!is_edns_rejected(ResponseCode::NXDomain));
        assert!(!is_edns_rejected(ResponseCode::ServFail));

        let mut chain8 = Message::response(0x4444, OpCode::Query);
        chain8.add_query(Query::query(
            Name::from_ascii("c0.test.").unwrap(),
            RecordType::A,
        ));
        for i in 0..MAX_CNAME_HOPS {
            chain8.add_answer(Record::from_rdata(
                Name::from_ascii(format!("c{i}.test.")).unwrap(),
                60,
                RData::CNAME(CNAME(
                    Name::from_ascii(format!("c{}.test.", i + 1)).unwrap(),
                )),
            ));
        }
        chain8.add_answer(Record::from_rdata(
            Name::from_ascii(format!("c{MAX_CNAME_HOPS}.test.")).unwrap(),
            30,
            RData::A(A(Ipv4Addr::new(198, 51, 100, 8))),
        ));
        let mut c8_visited = Vec::new();
        let mut c8_hops = 0;
        assert_eq!(
            extract_answer_ips(
                &chain8,
                &Name::from_ascii("c0.test.").unwrap(),
                RecordType::A,
                &mut c8_visited,
                &mut c8_hops,
            ),
            AnswerExtraction::Records {
                ips: vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 8))],
                min_ttl: 30,
            }
        );
        assert_eq!(c8_hops, MAX_CNAME_HOPS);

        let mut chain9 = Message::response(0x4445, OpCode::Query);
        chain9.add_query(Query::query(
            Name::from_ascii("d0.test.").unwrap(),
            RecordType::A,
        ));
        for i in 0..=MAX_CNAME_HOPS {
            chain9.add_answer(Record::from_rdata(
                Name::from_ascii(format!("d{i}.test.")).unwrap(),
                60,
                RData::CNAME(CNAME(
                    Name::from_ascii(format!("d{}.test.", i + 1)).unwrap(),
                )),
            ));
        }
        chain9.add_answer(Record::from_rdata(
            Name::from_ascii(format!("d{}.test.", MAX_CNAME_HOPS + 1)).unwrap(),
            30,
            RData::A(A(Ipv4Addr::new(198, 51, 100, 9))),
        ));
        let mut c9_visited = Vec::new();
        let mut c9_hops = 0;
        assert_eq!(
            extract_answer_ips(
                &chain9,
                &Name::from_ascii("d0.test.").unwrap(),
                RecordType::A,
                &mut c9_visited,
                &mut c9_hops,
            ),
            AnswerExtraction::CnameLimitOrLoop
        );

        let mut rng_state = 0u64;
        let ids: Vec<u16> = (0..16).map(|_| generate_txid(&mut rng_state)).collect();
        let is_sequential = ids.windows(2).all(|w| w[1] == w[0].wrapping_add(1));
        assert!(!is_sequential, "TXIDs must not be sequential: {ids:?}");
    }

    /// Pure unit tests for `/etc/hosts` (including scoped IPv6 and underscore
    /// hostnames), `/etc/resolv.conf`, search domain / `ndots` candidate
    /// ordering, and shard-local TTL cache expiry & capacity eviction.
    /// Miri-safe.
    #[test]
    fn hosts_resolv_conf_search_candidates_and_cache_eviction() {
        let lo_scope = resolve_ipv6_scope_id("lo").unwrap();
        let hosts = HostsTable::parse(
            "\u{feff}# comment\n127.0.0.1 localhost myhost.local my_app # inline\n::1 localhost\n10.0.0.5 app.internal APP\nfe80::1%lo link_lo\nfe80::2%7 link_num\nfe80::3%nonexistent_if_xyz skipped_link\n",
        );
        let lh = Name::from_ascii("LOCALHOST.").unwrap();
        assert_eq!(
            hosts.lookup(&lh),
            Some(
                &[
                    HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    HostIp::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                ][..]
            )
        );
        assert_eq!(
            hosts.lookup(&Name::from_ascii("app.").unwrap()),
            Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 0)][..])
        );
        assert_eq!(
            hosts.lookup(&Name::from_str_relaxed("my_app.").unwrap()),
            Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)][..])
        );
        let link_lo = hosts
            .lookup(&Name::from_str_relaxed("link_lo.").unwrap())
            .unwrap();
        assert_eq!(
            link_lo,
            &[HostIp::new(
                IpAddr::V6("fe80::1".parse().unwrap()),
                lo_scope
            )]
        );
        assert_eq!(
            link_lo[0].with_port(8080),
            SocketAddr::V6(SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                8080,
                0,
                lo_scope
            ))
        );
        let link_num = hosts
            .lookup(&Name::from_str_relaxed("link_num.").unwrap())
            .unwrap();
        assert_eq!(
            link_num[0].with_port(443),
            SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 443, 0, 7))
        );
        assert!(hosts
            .lookup(&Name::from_str_relaxed("skipped_link.").unwrap())
            .is_none());

        let resolv = parse_resolv_conf_bytes(
            b"nameserver 192.0.2.53\nnameserver 2001:db8::53\nnameserver fe80::1%lo # loopback scope\nsearch svc.local corp.local --\noptions ndots:2 timeout:3 attempts:4 edns0\n",
        );
        assert_eq!(
            resolv.nameservers,
            vec![
                "192.0.2.53:53".parse().unwrap(),
                "[2001:db8::53]:53".parse().unwrap(),
                SocketAddr::V6(SocketAddrV6::new(
                    "fe80::1".parse().unwrap(),
                    53,
                    0,
                    lo_scope
                )),
            ]
        );
        assert_eq!(resolv.ndots, 2);
        assert_eq!(resolv.timeout, Duration::from_secs(3));
        assert_eq!(resolv.attempts, 4);
        assert_eq!(resolv.search.len(), 2);

        let mut seen_scopes = Vec::new();
        let scoped_resolv = parse_resolv_conf_bytes_with(
            b"nameserver fe80::1%br-lan ; router\nnameserver fe80::2%eth0.100\nnameserver fe80::3%wg_0\nsearch lan.local\noptions ndots:3 use-vc\n",
            |zone| {
                seen_scopes.push(zone.to_owned());
                match zone {
                    "br-lan" => Ok(42),
                    "eth0.100" => Ok(43),
                    "wg_0" => Ok(44),
                    _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown")),
                }
            },
        );
        assert_eq!(seen_scopes, vec!["br-lan", "eth0.100", "wg_0"]);
        assert_eq!(
            scoped_resolv.nameservers,
            vec![
                SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 53, 0, 42)),
                SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 53, 0, 43)),
                SocketAddr::V6(SocketAddrV6::new("fe80::3".parse().unwrap(), 53, 0, 44)),
            ]
        );
        assert_eq!(scoped_resolv.ndots, 3);
        assert!(scoped_resolv.use_vc);
        assert_eq!(
            scoped_resolv.search,
            vec![Name::from_ascii("lan.local.").unwrap()]
        );

        let br_lan_resolv = parse_resolv_conf_bytes(b"nameserver fe80::1%br-lan\n");
        match resolve_ipv6_scope_id("br-lan") {
            Ok(idx) => {
                assert_eq!(
                    br_lan_resolv.nameservers,
                    vec![SocketAddr::V6(SocketAddrV6::new(
                        "fe80::1".parse().unwrap(),
                        53,
                        0,
                        idx
                    ))]
                );
            }
            Err(_) => {
                assert!(
                    br_lan_resolv.nameservers.is_empty(),
                    "explicit unresolvable scoped nameserver must not silently fall back to 127.0.0.1:53: {:?}",
                    br_lan_resolv.nameservers
                );
            }
        }

        let empty_resolv = parse_resolv_conf_bytes(b"# no nameservers\noptions ndots:2\n");
        assert_eq!(empty_resolv.nameservers, vec![FALLBACK_NAMESERVER]);
        assert_eq!(empty_resolv.ndots, 2);

        let (root, cands_rel) = build_search_candidates("web.dev", &resolv.search, 2).unwrap();
        assert_eq!(root, Name::from_ascii("web.dev.").unwrap());
        assert_eq!(
            cands_rel,
            vec![
                Name::from_ascii("web.dev.svc.local.").unwrap(),
                Name::from_ascii("web.dev.corp.local.").unwrap(),
                Name::from_ascii("web.dev.").unwrap(),
            ]
        );

        let (under_root, under_cands) =
            build_search_candidates("my_app", &resolv.search, 1).unwrap();
        assert_eq!(under_root, Name::from_str_relaxed("my_app.").unwrap());
        assert_eq!(
            under_cands,
            vec![
                Name::from_str_relaxed("my_app.svc.local.").unwrap(),
                Name::from_str_relaxed("my_app.corp.local.").unwrap(),
                Name::from_str_relaxed("my_app.").unwrap(),
            ]
        );
        let (under_fqdn_root, under_fqdn_cands) =
            build_search_candidates("web_1.local.", &resolv.search, 2).unwrap();
        assert_eq!(
            under_fqdn_root,
            Name::from_str_relaxed("web_1.local.").unwrap()
        );
        assert_eq!(under_fqdn_cands, vec![under_fqdn_root]);

        assert_eq!(
            build_search_candidates("bad host", &resolv.search, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            build_search_candidates("bad\0host", &resolv.search, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        let (_, cands_abs_first) =
            build_search_candidates("a.b.example.com", &resolv.search, 2).unwrap();
        assert_eq!(
            cands_abs_first[0],
            Name::from_ascii("a.b.example.com.").unwrap()
        );

        let (_, cands_fqdn) = build_search_candidates("exact.test.", &resolv.search, 5).unwrap();
        assert_eq!(cands_fqdn, vec![Name::from_ascii("exact.test.").unwrap()]);

        let base = Instant::now();
        let mut cache = DnsCache::new(2);
        let k1 = CacheKey::new(&Name::from_ascii("one.test.").unwrap(), RecordType::A);
        let k2 = CacheKey::new(&Name::from_ascii("two.test.").unwrap(), RecordType::A);
        let k3 = CacheKey::new(&Name::from_ascii("three.test.").unwrap(), RecordType::A);

        cache.insert(
            k1.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]),
            Duration::from_secs(10),
            3,
            base,
        );
        cache.insert(
            k2.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(2, 2, 2, 2))]),
            Duration::from_secs(10),
            0,
            base,
        );
        let hit1 = cache.get(&k1, base + Duration::from_secs(1)).unwrap();
        assert_eq!(hit1.2, 3);
        assert_eq!(hit1.1, base + Duration::from_secs(10));
        cache.insert(
            k3.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(3, 3, 3, 3))]),
            Duration::from_secs(10),
            0,
            base + Duration::from_secs(2),
        );
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k2, base + Duration::from_secs(3)).is_none());
        assert!(cache.get(&k1, base + Duration::from_secs(3)).is_some());
        assert!(cache.get(&k1, base + Duration::from_secs(11)).is_none());

        let k_zero = CacheKey::new(&Name::from_ascii("zero.test.").unwrap(), RecordType::A);
        cache.insert(
            k_zero.clone(),
            CachedOutcome::NoData,
            Duration::ZERO,
            0,
            base,
        );
        assert!(cache.get(&k_zero, base).is_none());

        let mut epoch_resolver = ShardDnsResolver::new(DnsConfig::system());
        let epoch_key = CacheKey::new(&Name::from_ascii("epoch.test.").unwrap(), RecordType::A);
        epoch_resolver.cache_insert_until(
            0,
            epoch_key.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            base + Duration::from_secs(60),
            1,
            base,
        );
        assert!(epoch_resolver.cache_get(0, &epoch_key, base).is_some());
        assert!(
            epoch_resolver.cache_get(1, &epoch_key, base).is_none(),
            "cache_get must reject reads with a mismatched config epoch"
        );
    }

    /// Verifies `DnsConfig` builder ergonomics, equality, defaults, and `ndots`
    /// clamping.
    #[test]
    fn dns_config_builders_and_defaults() {
        let sys = DnsConfig::system();
        assert_eq!(sys, DnsConfig::default());
        let ns: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let custom = DnsConfig::custom([ns])
            .timeout(Duration::from_millis(250))
            .attempts(3)
            .search_domains(["svc.local"])
            .ndots(2)
            .use_hosts_file(false)
            .cache_capacity(64);
        assert_eq!(custom, custom.clone());
        assert_ne!(custom, sys);
        assert_eq!(DnsConfig::system().ndots(50).ndots, Some(MAX_DNS_NDOTS));
    }

    /// Waits for an in-flight stale-while-revalidate background reload on
    /// `resolver` to finish applying its result.
    #[cfg(not(miri))]
    async fn wait_bg_reload_done(resolver: &Rc<RefCell<ShardDnsResolver>>) {
        let dl = Instant::now() + Duration::from_secs(5);
        while resolver.borrow().bg_reload.is_some() {
            assert!(
                Instant::now() < dl,
                "timed out waiting for background DNS system reload to finish"
            );
            Timer::new(Duration::from_millis(2)).await;
        }
    }

    /// Reads CPU time consumed by the calling thread via
    /// `CLOCK_THREAD_CPUTIME_ID`.
    #[cfg(not(miri))]
    fn thread_cpu_time() -> Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let ret = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        assert_eq!(ret, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    /// Verifies off-executor `spawn_blocking`-backed `/etc/resolv.conf` and
    /// `/etc/hosts` loading, stale-while-revalidate background reloads after
    /// cooldown, `Rc<EffectiveConfig>` reuse, transient I/O error preservation
    /// while still advancing cooldown, `ENOENT` fallback, epoch-guarded cache
    /// reads/writes, and zero file I/O for custom configs with hosts disabled.
    #[cfg(not(miri))]
    #[test]
    fn system_file_change_reloads_and_flushes_cache() {
        let dir = std::env::temp_dir().join(format!("glommio-dns-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolv_path = dir.join("resolv.conf");
        let hosts_path = dir.join("hosts");

        std::fs::write(&resolv_path, "nameserver 192.0.2.1\n").unwrap();
        std::fs::write(&hosts_path, "127.0.0.1 host-a.local\n").unwrap();

        let dir_for_cleanup = dir.clone();
        crate::LocalExecutor::default().run(async move {
            let t0 = Instant::now();
            let cooldown = Duration::from_secs(5);
            let resolver = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                DnsConfig::system(),
                resolv_path.clone(),
                hosts_path.clone(),
                cooldown,
            )));
            assert_eq!(resolver.borrow().resolv_state, FileLoadState::Unloaded);
            assert_eq!(resolver.borrow().hosts_state, FileLoadState::Unloaded);

            let cfg1 = prepare_lookup(&resolver, t0).await;
            assert_eq!(cfg1.nameservers, vec!["192.0.2.1:53".parse().unwrap()]);
            assert_eq!(
                cfg1.hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("host-a.local.").unwrap()),
                Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)][..])
            );

            let key = CacheKey::new(&Name::from_ascii("cached.test.").unwrap(), RecordType::A);
            resolver.borrow_mut().cache_insert_until(
                cfg1.epoch,
                key.clone(),
                CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]),
                t0 + Duration::from_secs(60),
                0,
                t0,
            );
            assert_eq!(resolver.borrow().cache.len(), 1);

            std::fs::write(&resolv_path, "nameserver 192.0.2.2\noptions ndots:3\n").unwrap();
            let cfg_throttled = prepare_lookup(&resolver, t0 + Duration::from_secs(2)).await;
            assert!(
                Rc::ptr_eq(&cfg1, &cfg_throttled),
                "lookup within cooldown must reuse cached EffectiveConfig without re-statting"
            );
            assert_eq!(
                resolver.borrow().cache.len(),
                1,
                "cache must remain intact while reload check is throttled"
            );

            let cfg_swr = prepare_lookup(&resolver, t0 + cooldown).await;
            assert!(
                Rc::ptr_eq(&cfg1, &cfg_swr),
                "stale-while-revalidate must return previous EffectiveConfig immediately while reloading in background"
            );
            wait_bg_reload_done(&resolver).await;
            let cfg2 = prepare_lookup(&resolver, t0 + cooldown).await;
            assert!(!Rc::ptr_eq(&cfg1, &cfg2));
            assert_eq!(cfg2.nameservers, vec!["192.0.2.2:53".parse().unwrap()]);
            assert_eq!(cfg2.ndots, 3);
            assert_eq!(
                resolver.borrow().cache.len(),
                0,
                "cache must flush when resolv.conf changes after cooldown"
            );

            let _ = prepare_lookup(&resolver, t0 + cooldown * 2).await;
            wait_bg_reload_done(&resolver).await;
            let cfg2_unchanged = prepare_lookup(&resolver, t0 + cooldown * 2).await;
            assert!(
                Rc::ptr_eq(&cfg2, &cfg2_unchanged),
                "re-statting unchanged files must keep the same Rc<EffectiveConfig>"
            );

            resolver.borrow_mut().cache_insert_until(
                cfg1.epoch,
                key.clone(),
                CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99))]),
                t0 + cooldown * 2 + Duration::from_secs(60),
                0,
                t0 + cooldown * 2,
            );
            assert_eq!(
                resolver.borrow().cache.len(),
                0,
                "stale pre-reload epoch must not repopulate flushed cache"
            );

            resolver.borrow_mut().cache_insert_until(
                cfg2.epoch,
                key.clone(),
                CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))]),
                t0 + cooldown * 4 + Duration::from_secs(60),
                0,
                t0 + cooldown * 2,
            );
            assert!(
                resolver
                    .borrow_mut()
                    .cache_get(cfg1.epoch, &key, t0 + cooldown * 2)
                    .is_none(),
                "stale pre-reload epoch must not read new-epoch cache entries"
            );
            assert!(resolver
                .borrow_mut()
                .cache_get(cfg2.epoch, &key, t0 + cooldown * 2)
                .is_some());

            std::fs::remove_file(&resolv_path).unwrap();
            std::fs::create_dir(&resolv_path).unwrap();
            let reloads_before_transient = resolver.borrow().blocking_reloads;
            let _ = prepare_lookup(&resolver, t0 + cooldown * 3).await;
            wait_bg_reload_done(&resolver).await;
            let cfg_transient = prepare_lookup(&resolver, t0 + cooldown * 3).await;
            assert!(
                Rc::ptr_eq(&cfg2, &cfg_transient),
                "transient EISDIR error must preserve last good EffectiveConfig"
            );
            assert_eq!(
                cfg_transient.nameservers,
                vec!["192.0.2.2:53".parse().unwrap()]
            );
            assert_eq!(
                resolver.borrow().cache.len(),
                1,
                "transient error must not flush cache"
            );
            assert_eq!(
                resolver.borrow().last_system_check,
                Some(t0 + cooldown * 3),
                "transient error must still advance reload cooldown to prevent reload storms"
            );
            for i in 1..=50u64 {
                let _ = prepare_lookup(&resolver, t0 + cooldown * 3 + Duration::from_millis(i))
                    .await;
            }
            assert_eq!(
                resolver.borrow().blocking_reloads - reloads_before_transient,
                1,
                "50 lookups within cooldown after transient error must trigger at most 1 blocking reload"
            );

            std::fs::remove_dir(&resolv_path).unwrap();
            std::fs::write(&resolv_path, "nameserver 192.0.2.3\n").unwrap();
            let _ = prepare_lookup(&resolver, t0 + cooldown * 4).await;
            wait_bg_reload_done(&resolver).await;
            let cfg_recovered = prepare_lookup(&resolver, t0 + cooldown * 4).await;
            assert_eq!(
                cfg_recovered.nameservers,
                vec!["192.0.2.3:53".parse().unwrap()],
                "recovery after cooldown must reload new resolv.conf"
            );
            assert_eq!(resolver.borrow().cache.len(), 0);

            resolver.borrow_mut().cache_insert_until(
                cfg_recovered.epoch,
                key.clone(),
                CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))]),
                t0 + cooldown * 5 + Duration::from_secs(60),
                0,
                t0 + cooldown * 4,
            );
            std::fs::remove_file(&resolv_path).unwrap();
            std::fs::remove_file(&hosts_path).unwrap();
            let _ = prepare_lookup(&resolver, t0 + cooldown * 5).await;
            wait_bg_reload_done(&resolver).await;
            let cfg_absent = prepare_lookup(&resolver, t0 + cooldown * 5).await;
            assert_eq!(cfg_absent.nameservers, vec![FALLBACK_NAMESERVER]);
            assert_eq!(
                cfg_absent
                    .hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("localhost.").unwrap()),
                Some(
                    &[
                        HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                        HostIp::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                    ][..]
                )
            );
            assert_eq!(resolver.borrow().resolv_state, FileLoadState::Absent);
            assert_eq!(resolver.borrow().hosts_state, FileLoadState::Absent);
            assert_eq!(
                resolver.borrow().cache.len(),
                0,
                "ENOENT removal must flush cache and apply documented fallbacks"
            );

            let _ = prepare_lookup(&resolver, t0 + cooldown * 6).await;
            wait_bg_reload_done(&resolver).await;
            let cfg_still_absent = prepare_lookup(&resolver, t0 + cooldown * 6).await;
            assert!(
                Rc::ptr_eq(&cfg_absent, &cfg_still_absent),
                "unchanged ENOENT state must keep the same EffectiveConfig"
            );

            std::fs::write(&hosts_path, "127.0.0.2 host-b.local\n").unwrap();
            let _ = prepare_lookup(&resolver, t0 + cooldown * 7).await;
            wait_bg_reload_done(&resolver).await;
            let cfg_hosts_new = prepare_lookup(&resolver, t0 + cooldown * 7).await;
            assert_eq!(
                cfg_hosts_new
                    .hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("host-b.local.").unwrap()),
                Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 0)][..])
            );

            assert!(
                resolver.borrow().blocking_reloads > 0,
                "system reload checks must run via off-executor spawn_blocking"
            );
            let custom = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                DnsConfig::custom(["127.0.0.1:5353".parse().unwrap()])
                    .search_domains(["svc.local"])
                    .use_hosts_file(false),
                dir.join("missing-resolv"),
                dir.join("missing-hosts"),
                Duration::ZERO,
            )));
            let c1 = prepare_lookup(&custom, t0).await;
            let c2 = prepare_lookup(&custom, t0 + Duration::from_secs(60)).await;
            assert_eq!(
                custom.borrow().blocking_reloads,
                0,
                "custom config with hosts disabled must perform zero spawn_blocking file I/O"
            );
            assert_eq!(custom.borrow().resolv_state, FileLoadState::Unloaded);
            assert_eq!(custom.borrow().hosts_state, FileLoadState::Unloaded);
            assert!(custom.borrow().last_system_check.is_none());
            assert!(
                Rc::ptr_eq(&c1, &c2),
                "custom config with hosts disabled must reuse cached EffectiveConfig"
            );
        });

        let _ = std::fs::remove_dir_all(&dir_for_cleanup);
    }

    /// Converts a pre-bound `std::net::TcpListener` into a Glommio
    /// [`TcpListener`](crate::net::TcpListener) for local mock DNS tests.
    ///
    /// # Safety
    ///
    /// `std_tcp.into_raw_fd()` transfers unique ownership of a valid, open
    /// listening socket descriptor directly to `TcpListener::from_raw_fd`.
    #[cfg(not(miri))]
    fn mock_tcp_listener(std_tcp: std::net::TcpListener) -> crate::net::TcpListener {
        use std::os::fd::{FromRawFd, IntoRawFd};
        unsafe { crate::net::TcpListener::from_raw_fd(std_tcp.into_raw_fd()) }
    }

    /// Verifies real shard-local async UDP + TCP fallback (including plain-TCP
    /// retry without EDNS when TCP fallback rejects EDNS with `BADVERS`),
    /// parallel `A`+`AAAA`, spoofed-TXID rejection, nameserver failover,
    /// search-domain expansion, and TTL caching against an in-process mock DNS
    /// server on the same `LocalExecutor`.
    #[cfg(not(miri))]
    #[test]
    fn native_async_dns_udp_tcp_fallback_spoof_failover_and_cache() {
        use hickory_proto::rr::rdata::AAAA;
        use std::cell::Cell;

        let mut bound_pair = None;
        for _ in 0..32 {
            let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = u.local_addr().unwrap();
            if let Ok(t) = std::net::TcpListener::bind(addr) {
                bound_pair = Some((u, t, addr));
                break;
            }
        }
        let (std_udp, std_tcp, server_addr) = bound_pair.expect("failed to bind UDP+TCP test port");

        let dead_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_udp.local_addr().unwrap();

        let cfg = DnsConfig::custom([dead_addr, server_addr])
            .timeout(Duration::from_millis(80))
            .attempts(2)
            .search_domains(["corp.test"])
            .ndots(1)
            .use_hosts_file(false)
            .cache_capacity(128);

        let ex = crate::LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap();

        ex.run(async move {
            let _keep_dead = dead_udp;
            let udp = UdpSocket::from(Socket::from(std_udp));
            let tcp = mock_tcp_listener(std_tcp);
            let udp_queries = Rc::new(Cell::new(0usize));
            let tcp_queries = Rc::new(Cell::new(0usize));
            let tcp_edns_rejected = Rc::new(Cell::new(0usize));
            let tcp_plain_succeeded = Rc::new(Cell::new(0usize));

            let udp_task = crate::spawn_local({
                let udp_queries = Rc::clone(&udp_queries);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        udp_queries.set(udp_queries.get() + 1);
                        let q = req.queries[0].clone();
                        let qname_str = q.name.to_ascii().to_ascii_lowercase();

                        if qname_str == "spoof.test." {
                            let mut spoof =
                                Message::response(req.metadata.id.wrapping_add(1), OpCode::Query);
                            spoof.add_query(q.clone());
                            spoof.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::new(203, 0, 113, 66))),
                            ));
                            let _ = udp.send_to(&spoof.to_vec().unwrap(), peer).await;
                        }

                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        match (qname_str.as_str(), q.query_type) {
                            ("dual.test.", RecordType::A) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 1))),
                                ));
                            }
                            ("dual.test.", RecordType::AAAA) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                                ));
                            }
                            ("spoof.test.", RecordType::A) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 2))),
                                ));
                            }
                            ("trunc.test." | "trunc-badvers.test.", RecordType::A) => {
                                resp.metadata.truncation = true;
                            }
                            ("short.corp.test.", RecordType::A) => {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 3))),
                                ));
                            }
                            _ => {
                                resp.metadata.response_code = ResponseCode::NXDomain;
                            }
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let tcp_task = crate::spawn_local({
                let tcp_queries = Rc::clone(&tcp_queries);
                let tcp_edns_rejected = Rc::clone(&tcp_edns_rejected);
                let tcp_plain_succeeded = Rc::clone(&tcp_plain_succeeded);
                async move {
                    loop {
                        let Ok(mut stream) = tcp.accept().await else {
                            break;
                        };
                        let mut len_buf = [0u8; 2];
                        if stream.read_exact(&mut len_buf).await.is_err() {
                            continue;
                        }
                        let len = u16::from_be_bytes(len_buf) as usize;
                        let mut req_buf = vec![0u8; len];
                        if stream.read_exact(&mut req_buf).await.is_err() {
                            continue;
                        }
                        let Ok(req) = Message::from_vec(&req_buf) else {
                            continue;
                        };
                        tcp_queries.set(tcp_queries.get() + 1);
                        let q = req.queries[0].clone();
                        let qname_str = q.name.to_ascii().to_ascii_lowercase();
                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        if qname_str == "trunc-badvers.test." {
                            if req.edns.is_some() {
                                tcp_edns_rejected.set(tcp_edns_rejected.get() + 1);
                                resp.metadata.response_code = ResponseCode::BADVERS;
                                resp.set_edns(Edns::new());
                            } else {
                                tcp_plain_succeeded.set(tcp_plain_succeeded.get() + 1);
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 44))),
                                ));
                            }
                        } else {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::A(A(Ipv4Addr::new(127, 0, 0, 9))),
                            ));
                        }
                        let wire = resp.to_vec().unwrap();
                        let mut framed = Vec::with_capacity(2 + wire.len());
                        framed.extend_from_slice(&(wire.len() as u16).to_be_bytes());
                        framed.extend_from_slice(&wire);
                        let _ = stream.write_all(&framed).await;
                    }
                }
            });

            let dual: Vec<SocketAddr> = lookup_host(("dual.test", 8080)).await.unwrap().collect();
            assert_eq!(
                dual,
                vec![
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 8080)),
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)),
                ]
            );
            let queries_after_dual = udp_queries.get();
            let dual_cached: Vec<SocketAddr> =
                lookup_host(("dual.test", 8081)).await.unwrap().collect();
            assert_eq!(
                dual_cached,
                vec![
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 8081)),
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 8081)),
                ]
            );
            assert_eq!(
                udp_queries.get(),
                queries_after_dual,
                "cached lookup must not hit UDP server"
            );

            let rejected_before = UDP_REJECTED_PACKETS.with(Cell::get);
            let spoofed: Vec<SocketAddr> =
                lookup_host(("spoof.test", 443)).await.unwrap().collect();
            assert_eq!(spoofed, vec![SocketAddr::from(([127, 0, 0, 2], 443))]);
            let rejected_delta = UDP_REJECTED_PACKETS.with(Cell::get) - rejected_before;
            assert!(
                rejected_delta >= 1,
                "expected at least 1 spoofed UDP response to be rejected, got {rejected_delta}"
            );

            let trunc: Vec<SocketAddr> = lookup_host(("trunc.test", 443)).await.unwrap().collect();
            assert_eq!(trunc, vec![SocketAddr::from(([127, 0, 0, 9], 443))]);
            assert_eq!(tcp_queries.get(), 1);

            let trunc_badvers: Vec<SocketAddr> = lookup_host(("trunc-badvers.test", 443))
                .await
                .unwrap()
                .collect();
            assert_eq!(
                trunc_badvers,
                vec![SocketAddr::from(([127, 0, 0, 44], 443))]
            );
            assert_eq!(tcp_edns_rejected.get(), 1);
            assert_eq!(tcp_plain_succeeded.get(), 1);
            assert_eq!(tcp_queries.get(), 3);

            let searched: Vec<SocketAddr> = lookup_host(("short", 80)).await.unwrap().collect();
            assert_eq!(searched, vec![SocketAddr::from(([127, 0, 0, 3], 80))]);

            udp_task.cancel().await;
            tcp_task.cancel().await;
        });
    }

    /// Regression test covering cached cross-zone CNAME hops (no `RefCell`
    /// double-borrow panic), EDNS0 RCODE 16 (`BADVERS` / `BADSIG`) fallback to
    /// plain DNS, underscore hostnames, uniform 8-hop vs 9-hop cross-zone CNAME
    /// bounds, and recursive NODATA CNAME + SOA short-circuiting.
    #[cfg(not(miri))]
    #[test]
    fn native_async_dns_cached_cname_badvers_underscore_and_cname_bounds() {
        use std::cell::Cell;

        let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = std_udp.local_addr().unwrap();

        let cfg = DnsConfig::custom([server_addr])
            .timeout(Duration::from_millis(250))
            .attempts(1)
            .use_hosts_file(false)
            .cache_capacity(128);

        let ex = crate::LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap();

        ex.run(async move {
            let udp = UdpSocket::from(Socket::from(std_udp));
            let target_queries = Rc::new(Cell::new(0usize));
            let badvers_edns_seen = Rc::new(Cell::new(0usize));
            let badvers_plain_seen = Rc::new(Cell::new(0usize));
            let nodata_target_queries = Rc::new(Cell::new(0usize));

            let udp_task = crate::spawn_local({
                let target_queries = Rc::clone(&target_queries);
                let badvers_edns_seen = Rc::clone(&badvers_edns_seen);
                let badvers_plain_seen = Rc::clone(&badvers_plain_seen);
                let nodata_target_queries = Rc::clone(&nodata_target_queries);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();

                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());

                        let make_soa = || {
                            Record::from_rdata(
                                Name::from_ascii("test.").unwrap(),
                                60,
                                RData::SOA(SOA::new(
                                    Name::from_ascii("ns.test.").unwrap(),
                                    Name::from_ascii("admin.test.").unwrap(),
                                    1,
                                    3600,
                                    600,
                                    86400,
                                    60,
                                )),
                            )
                        };

                        if qname == "target.cname.test." {
                            target_queries.set(target_queries.get() + 1);
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 21))),
                                ));
                            } else {
                                resp.add_authority(make_soa());
                            }
                        } else if qname == "alias.cname.test." {
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                30,
                                RData::CNAME(CNAME(
                                    Name::from_ascii("target.cname.test.").unwrap(),
                                )),
                            ));
                        } else if qname == "badvers.test." {
                            if req.edns.is_some() {
                                badvers_edns_seen.set(badvers_edns_seen.get() + 1);
                                resp.metadata.response_code = ResponseCode::BADVERS;
                                resp.set_edns(Edns::new());
                            } else {
                                badvers_plain_seen.set(badvers_plain_seen.get() + 1);
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(127, 0, 0, 22))),
                                    ));
                                } else {
                                    resp.add_authority(make_soa());
                                }
                            }
                        } else if qname == "my_app.test." {
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 23))),
                                ));
                            } else {
                                resp.add_authority(make_soa());
                            }
                        } else if qname == "nodata-alias.test." {
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::new(127, 0, 0, 30))),
                                ));
                            } else {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::CNAME(CNAME(
                                        Name::from_ascii("nodata-target.test.").unwrap(),
                                    )),
                                ));
                                resp.add_authority(make_soa());
                            }
                        } else if qname == "nodata-target.test." {
                            nodata_target_queries.set(nodata_target_queries.get() + 1);
                            resp.add_authority(make_soa());
                        } else if let Some(idx_str) = qname
                            .strip_prefix("hop")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                if idx < MAX_CNAME_HOPS {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::CNAME(CNAME(
                                            Name::from_ascii(format!("hop{}.test.", idx + 1))
                                                .unwrap(),
                                        )),
                                    ));
                                } else if idx == MAX_CNAME_HOPS && q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(127, 0, 0, 28))),
                                    ));
                                }
                            }
                        } else if let Some(idx_str) = qname
                            .strip_prefix("long")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                if idx <= MAX_CNAME_HOPS {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::CNAME(CNAME(
                                            Name::from_ascii(format!("long{}.test.", idx + 1))
                                                .unwrap(),
                                        )),
                                    ));
                                } else if idx == MAX_CNAME_HOPS + 1 && q.query_type == RecordType::A
                                {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(127, 0, 0, 29))),
                                    ));
                                }
                            }
                        } else {
                            resp.metadata.response_code = ResponseCode::NXDomain;
                        }

                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let target: Vec<SocketAddr> =
                lookup_host("target.cname.test:80").await.unwrap().collect();
            assert_eq!(target, vec![SocketAddr::from(([127, 0, 0, 21], 80))]);
            let queries_before_alias = target_queries.get();
            assert_eq!(queries_before_alias, 2);

            let alias: Vec<SocketAddr> =
                lookup_host("alias.cname.test:80").await.unwrap().collect();
            assert_eq!(alias, vec![SocketAddr::from(([127, 0, 0, 21], 80))]);
            assert_eq!(
                target_queries.get(),
                queries_before_alias,
                "cached CNAME target must be served without upstream re-query"
            );

            let badvers: Vec<SocketAddr> = lookup_host("badvers.test:80").await.unwrap().collect();
            assert_eq!(badvers, vec![SocketAddr::from(([127, 0, 0, 22], 80))]);
            assert!(
                badvers_edns_seen.get() >= 1 && badvers_plain_seen.get() >= 1,
                "BADVERS (RCODE 16) must trigger plain-DNS retry without EDNS"
            );

            let underscore: Vec<SocketAddr> =
                lookup_host("my_app.test:80").await.unwrap().collect();
            assert_eq!(underscore, vec![SocketAddr::from(([127, 0, 0, 23], 80))]);

            let hop8: Vec<SocketAddr> = lookup_host("hop0.test:80").await.unwrap().collect();
            assert_eq!(hop8, vec![SocketAddr::from(([127, 0, 0, 28], 80))]);

            assert!(
                lookup_host("long0.test:80").await.is_err(),
                "9-hop cross-zone CNAME chain must exceed MAX_CNAME_HOPS"
            );

            let nodata_alias: Vec<SocketAddr> =
                lookup_host("nodata-alias.test:80").await.unwrap().collect();
            assert_eq!(nodata_alias, vec![SocketAddr::from(([127, 0, 0, 30], 80))]);
            assert_eq!(
                nodata_target_queries.get(),
                0,
                "recursive NODATA CNAME with SOA must not issue redundant follow-up query"
            );

            udp_task.cancel().await;
        });
    }

    /// Verifies CNAME hop-limit enforcement on cached alias tails, absolute
    /// earliest-expiry capping across multi-hop CNAME chains, and RFC 2308
    /// `NXDomain` negative-cache capping by in-packet CNAME TTLs.
    #[cfg(not(miri))]
    #[test]
    fn native_async_dns_cname_cache_expiry_nxdomain_and_cached_hop_limit() {
        use std::cell::Cell;

        let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = std_udp.local_addr().unwrap();

        let cfg = DnsConfig::custom([server_addr])
            .timeout(Duration::from_secs(2))
            .attempts(1)
            .use_hosts_file(false)
            .cache_capacity(128);

        let ex = crate::LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap();

        ex.run(async move {
            let udp = Rc::new(UdpSocket::from(Socket::from(std_udp)));
            let tail0_queries = Rc::new(Cell::new(0usize));
            let slow_hop0_queries = Rc::new(Cell::new(0usize));
            let nx_short_queries = Rc::new(Cell::new(0usize));

            let udp_task = crate::spawn_local({
                let udp = Rc::clone(&udp);
                let tail0_queries = Rc::clone(&tail0_queries);
                let slow_hop0_queries = Rc::clone(&slow_hop0_queries);
                let nx_short_queries = Rc::clone(&nx_short_queries);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();

                        if qname == "slow-hop1.test." {
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(1100)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(127, 0, 0, 52))),
                                    ));
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                            continue;
                        }

                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());

                        let make_soa = |min_ttl: u32| {
                            Record::from_rdata(
                                Name::from_ascii("test.").unwrap(),
                                min_ttl,
                                RData::SOA(SOA::new(
                                    Name::from_ascii("ns.test.").unwrap(),
                                    Name::from_ascii("admin.test.").unwrap(),
                                    1,
                                    3600,
                                    600,
                                    86400,
                                    min_ttl,
                                )),
                            )
                        };

                        if qname == "tail0.test." {
                            tail0_queries.set(tail0_queries.get() + 1);
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                60,
                                RData::CNAME(CNAME(Name::from_ascii("tail1.test.").unwrap())),
                            ));
                        } else if let Some(idx_str) = qname
                            .strip_prefix("tail")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                if idx < 4 {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::CNAME(CNAME(
                                            Name::from_ascii(format!("tail{}.test.", idx + 1))
                                                .unwrap(),
                                        )),
                                    ));
                                } else if idx == 4 && q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(127, 0, 0, 51))),
                                    ));
                                } else {
                                    resp.add_authority(make_soa(60));
                                }
                            }
                        } else if let Some(idx_str) = qname
                            .strip_prefix("ok")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                let next = if idx < 3 {
                                    format!("ok{}.test.", idx + 1)
                                } else {
                                    String::from("tail0.test.")
                                };
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::CNAME(CNAME(Name::from_ascii(next).unwrap())),
                                ));
                            }
                        } else if let Some(idx_str) = qname
                            .strip_prefix("over")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                let next = if idx < 4 {
                                    format!("over{}.test.", idx + 1)
                                } else {
                                    String::from("tail0.test.")
                                };
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::CNAME(CNAME(Name::from_ascii(next).unwrap())),
                                ));
                            }
                        } else if qname == "slow-hop0.test." {
                            slow_hop0_queries.set(slow_hop0_queries.get() + 1);
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                1,
                                RData::CNAME(CNAME(Name::from_ascii("slow-hop1.test.").unwrap())),
                            ));
                        } else if qname == "nx-short.test." {
                            nx_short_queries.set(nx_short_queries.get() + 1);
                            resp.metadata.response_code = ResponseCode::NXDomain;
                            resp.add_answer(Record::from_rdata(
                                q.name.clone(),
                                1,
                                RData::CNAME(CNAME(Name::from_ascii("nx-gone.test.").unwrap())),
                            ));
                            resp.add_authority(make_soa(60));
                        } else {
                            resp.metadata.response_code = ResponseCode::NXDomain;
                        }

                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let tail: Vec<SocketAddr> = lookup_host("tail0.test:80").await.unwrap().collect();
            assert_eq!(tail, vec![SocketAddr::from(([127, 0, 0, 51], 80))]);
            let tail0_hits_after_warm = tail0_queries.get();
            assert_eq!(tail0_hits_after_warm, 2);

            let ok8: Vec<SocketAddr> = lookup_host("ok0.test:80").await.unwrap().collect();
            assert_eq!(ok8, vec![SocketAddr::from(([127, 0, 0, 51], 80))]);
            assert_eq!(
                tail0_queries.get(),
                tail0_hits_after_warm,
                "8-hop chain ending in cached 4-hop tail must reuse cache"
            );

            assert!(
                lookup_host("over0.test:80").await.is_err(),
                "9-hop chain ending in cached 4-hop tail must exceed MAX_CNAME_HOPS"
            );
            assert_eq!(
                tail0_queries.get(),
                tail0_hits_after_warm,
                "over-limit rejection on cached tail must not re-query upstream"
            );

            let slow1: Vec<SocketAddr> = lookup_host("slow-hop0.test:80").await.unwrap().collect();
            assert_eq!(slow1, vec![SocketAddr::from(([127, 0, 0, 52], 80))]);
            let slow_hits_after_first = slow_hop0_queries.get();
            assert!(slow_hits_after_first >= 1);

            let slow2: Vec<SocketAddr> = lookup_host("slow-hop0.test:80").await.unwrap().collect();
            assert_eq!(slow2, vec![SocketAddr::from(([127, 0, 0, 52], 80))]);
            assert!(
                slow_hop0_queries.get() > slow_hits_after_first,
                "CNAME chain whose earlier hop expired mid-flight must not be cached"
            );

            assert!(lookup_host("nx-short.test:80").await.is_err());
            let nx_hits_after_first = nx_short_queries.get();
            assert_eq!(nx_hits_after_first, 2);

            assert!(lookup_host("nx-short.test:80").await.is_err());
            assert_eq!(
                nx_short_queries.get(),
                nx_hits_after_first,
                "NXDomain should be served from negative cache before 1s CNAME TTL expires"
            );

            Timer::new(Duration::from_millis(1150)).await;
            assert!(lookup_host("nx-short.test:80").await.is_err());
            assert!(
                nx_short_queries.get() > nx_hits_after_first,
                "NXDomain negative cache must expire after 1s CNAME TTL, not 60s SOA TTL"
            );

            udp_task.cancel().await;
        });
    }

    /// Pure Miri-safe unit tests for WHATWG "ends in a number" rejection,
    /// RFC 6761 `localhost` / `*.localhost` short-circuiting, `resolv.conf`
    /// option clamping, `DnsError` downcasting & cloning, `LazyDnsResolver`
    /// laziness, `O(1)` LRU cache eviction + lazy TTL separation, and
    /// `MAX_RECORDS_PER_ENTRY` record capping + deduplication.
    #[test]
    fn hardening_unit_rules_lru_clamping_errors_and_record_cap() {
        for rejected in [
            "127.1",
            "0x7f.0.0.1",
            "2130706433",
            "1.2.3.4.5",
            "127.0.0.1.",
            "0x",
            "0X",
            "0177.0.0.1",
        ] {
            let err = futures_lite::future::block_on((rejected, 80).resolve()).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for numeric host {rejected:?}, got {err:?}"
            );
            let err_str =
                futures_lite::future::block_on(format!("{rejected}:80").resolve()).unwrap_err();
            assert_eq!(
                err_str.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {rejected}:80, got {err_str:?}"
            );
        }

        let colon_err = futures_lite::future::block_on("::1:1".resolve()).unwrap_err();
        assert_eq!(colon_err.kind(), io::ErrorKind::InvalidInput);

        for name in ["1password.com", "3m.com", "123.example.com", "example.com."] {
            assert!(
                !host_ends_in_number(name),
                "valid hostname {name:?} must not be rejected as numeric"
            );
            match (name, 80).resolve().into_connect_target() {
                ConnectTarget::Hostname { host, port } => {
                    assert_eq!(host, name);
                    assert_eq!(port, 80);
                }
                ConnectTarget::Ready(other) => {
                    panic!("expected hostname connect target for {name:?}, got {other:?}")
                }
            }
        }

        let lit: Vec<SocketAddr> = futures_lite::future::block_on(("127.0.0.1", 80).resolve())
            .unwrap()
            .collect();
        assert_eq!(lit, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);

        let expected_loopback = vec![
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080)),
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0)),
        ];
        for lh in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "foo.localhost",
            "a.b.localhost.",
            "日本語.localhost",
            "日本語.localhost.",
        ] {
            assert!(
                is_rfc6761_localhost(lh),
                "expected RFC 6761 localhost match for {lh:?}"
            );
            let got: Vec<SocketAddr> = futures_lite::future::block_on((lh, 8080).resolve())
                .unwrap()
                .collect();
            assert_eq!(got, expected_loopback, "unexpected loopback for {lh:?}");
        }

        for non_localhost_utf8 in ["日本語.jp", "aélocalhost", "münchen.de"] {
            assert!(
                !is_rfc6761_localhost(non_localhost_utf8),
                "non-localhost UTF-8 hostname {non_localhost_utf8:?} must return false without panicking"
            );
            match (non_localhost_utf8, 80).resolve().into_connect_target() {
                ConnectTarget::Hostname { host, port } => {
                    assert_eq!(host, non_localhost_utf8);
                    assert_eq!(port, 80);
                }
                ConnectTarget::Ready(other) => {
                    panic!(
                        "expected hostname target for UTF-8 host {non_localhost_utf8:?}, got {other:?}"
                    )
                }
            }
        }

        assert_eq!(
            dns_socket_permits_for_nofile(0, 4),
            MIN_CONCURRENT_DNS_SOCKETS
        );
        assert_eq!(
            dns_socket_permits_for_nofile(64, 1),
            MIN_CONCURRENT_DNS_SOCKETS
        );
        assert_eq!(
            dns_socket_permits_for_nofile(64, 4),
            MIN_CONCURRENT_DNS_SOCKETS
        );
        assert_eq!(dns_socket_permits_for_nofile(512, 4), 32);
        assert_eq!(
            dns_socket_permits_for_nofile(1024, 4),
            MAX_CONCURRENT_DNS_SOCKETS
        );
        assert_eq!(dns_socket_permits_for_nofile(1024, 8), 32);
        assert_eq!(dns_socket_permits_for_nofile(1024, 16), 16);
        assert_eq!(
            dns_socket_permits_for_nofile(1024, 64),
            MIN_CONCURRENT_DNS_SOCKETS
        );
        assert_eq!(dns_socket_permits_for_nofile(2048, 64), 8);
        assert_eq!(
            dns_socket_permits_for_nofile(1_048_576, 64),
            MAX_CONCURRENT_DNS_SOCKETS
        );

        let clamped_resolv = parse_resolv_conf_bytes(
            b"nameserver 192.0.2.1\nnameserver 192.0.2.2\nnameserver 192.0.2.3\nnameserver 192.0.2.4\nnameserver 192.0.2.5\noptions timeout:99 attempts:99 ndots:50\n",
        );
        assert_eq!(
            clamped_resolv.nameservers,
            vec![
                "192.0.2.1:53".parse().unwrap(),
                "192.0.2.2:53".parse().unwrap(),
                "192.0.2.3:53".parse().unwrap(),
            ]
        );
        assert_eq!(
            clamped_resolv.timeout,
            Duration::from_secs(u64::from(MAX_RESOLV_TIMEOUT_SECS))
        );
        assert_eq!(clamped_resolv.attempts, MAX_RESOLV_ATTEMPTS as usize);
        assert_eq!(clamped_resolv.ndots, MAX_DNS_NDOTS);

        let zero_resolv = parse_resolv_conf_bytes(b"options timeout:0 attempts:0 ndots:0\n");
        assert_eq!(zero_resolv.timeout, Duration::from_secs(1));
        assert_eq!(zero_resolv.attempts, 1);
        assert_eq!(zero_resolv.ndots, 0);

        let srv: SocketAddr = "192.0.2.9:53".parse().unwrap();
        let all_errs = [
            (
                dns_no_records_error(),
                io::ErrorKind::Other,
                DnsError::NoRecords,
            ),
            (
                dns_server_failure_error(srv, 2),
                io::ErrorKind::Other,
                DnsError::ServerFailure {
                    server: srv,
                    rcode: 2,
                },
            ),
            (
                dns_timeout_error(),
                io::ErrorKind::TimedOut,
                DnsError::Timeout,
            ),
            (
                dns_no_nameservers_error(),
                io::ErrorKind::InvalidInput,
                DnsError::NoNameservers,
            ),
            (
                wrap_nameserver_transport_error(
                    srv,
                    io::Error::from_raw_os_error(libc::ECONNREFUSED),
                ),
                io::ErrorKind::ConnectionRefused,
                DnsError::Unreachable { server: srv },
            ),
            (
                wrap_nameserver_transport_error(
                    srv,
                    io::Error::from_raw_os_error(libc::ENETUNREACH),
                ),
                io::ErrorKind::NetworkUnreachable,
                DnsError::Unreachable { server: srv },
            ),
        ];
        for (io_err, expected_kind, expected_variant) in all_errs {
            assert_eq!(io_err.kind(), expected_kind);
            assert!(io_err.raw_os_error().is_none());
            assert!(!io_err.to_string().is_empty());
            let downcast = io_err
                .get_ref()
                .and_then(|e| e.downcast_ref::<DnsError>())
                .expect("expected DnsError inner source");
            assert_eq!(downcast, &expected_variant);
            let cloned = clone_io_error(&io_err);
            assert_eq!(cloned.kind(), expected_kind);
            assert_eq!(
                cloned.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&expected_variant)
            );
        }
        let no_double_timeout = wrap_nameserver_transport_error(srv, dns_timeout_error());
        assert_eq!(
            no_double_timeout
                .get_ref()
                .and_then(|e| e.downcast_ref::<DnsError>()),
            Some(&DnsError::Timeout)
        );
        let no_double_sf = wrap_nameserver_transport_error(srv, dns_server_failure_error(srv, 2));
        assert_eq!(
            no_double_sf
                .get_ref()
                .and_then(|e| e.downcast_ref::<DnsError>()),
            Some(&DnsError::ServerFailure {
                server: srv,
                rcode: 2,
            })
        );
        for raw_errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            let preserved =
                wrap_nameserver_transport_error(srv, io::Error::from_raw_os_error(raw_errno));
            assert_eq!(
                preserved.raw_os_error(),
                Some(raw_errno),
                "local resource exhaustion errno {raw_errno} must not be wrapped as DnsError::Unreachable"
            );
            assert!(
                preserved
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>())
                    .is_none(),
                "local resource exhaustion errno {raw_errno} must not downcast to DnsError"
            );
        }

        let mut lazy = LazyDnsResolver::new(DnsConfig::system());
        assert!(matches!(lazy, LazyDnsResolver::Uninit(Some(_))));
        let r1 = lazy.get_or_init().unwrap();
        let r2 = lazy.get_or_init().unwrap();
        assert!(Rc::ptr_eq(&r1, &r2));
        assert!(LazyDnsResolver::unavailable().get_or_init().is_none());

        let t0 = Instant::now();
        let mut lru = DnsCache::new(2);
        let ka = CacheKey::new(&Name::from_ascii("a.lru.test.").unwrap(), RecordType::A);
        let kb = CacheKey::new(&Name::from_ascii("b.lru.test.").unwrap(), RecordType::A);
        let kc = CacheKey::new(&Name::from_ascii("c.lru.test.").unwrap(), RecordType::A);

        lru.insert(
            ka.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]),
            Duration::from_secs(5),
            0,
            t0,
        );
        lru.insert(
            kb.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))]),
            Duration::from_secs(60),
            0,
            t0,
        );
        assert!(lru.get(&ka, t0 + Duration::from_secs(1)).is_some());
        lru.insert(
            kc.clone(),
            CachedOutcome::Records(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))]),
            Duration::from_secs(60),
            0,
            t0 + Duration::from_secs(10),
        );
        assert_eq!(lru.len(), 2);
        assert!(
            lru.get(&kb, t0 + Duration::from_secs(10)).is_none(),
            "O(1) LRU eviction must evict the LRU tail (kb) without scanning expired entries"
        );
        assert!(
            lru.get(&ka, t0 + Duration::from_secs(10)).is_none(),
            "lazy TTL expiration on get must remove expired MRU entry ka"
        );
        assert_eq!(lru.len(), 1);
        assert!(lru.get(&kc, t0 + Duration::from_secs(10)).is_some());

        let mut cap1 = DnsCache::new(1);
        cap1.insert(
            ka.clone(),
            CachedOutcome::NoData,
            Duration::from_secs(60),
            0,
            t0,
        );
        cap1.insert(
            ka.clone(),
            CachedOutcome::NxDomain,
            Duration::from_secs(60),
            0,
            t0,
        );
        assert_eq!(cap1.len(), 1);
        assert_eq!(cap1.get(&ka, t0).unwrap().0, CachedOutcome::NxDomain);
        cap1.insert(
            kb.clone(),
            CachedOutcome::NoData,
            Duration::from_secs(60),
            0,
            t0,
        );
        assert_eq!(cap1.len(), 1);
        assert!(cap1.get(&ka, t0).is_none());
        assert!(cap1.get(&kb, t0).is_some());

        let qname = Name::from_ascii("huge.test.").unwrap();
        let mut huge_resp = Message::response(0x5555, OpCode::Query);
        huge_resp.add_query(Query::query(qname.clone(), RecordType::A));
        for i in 0..2700u32 {
            let ip_idx = if i < 200 { i % 10 } else { i };
            let ip = Ipv4Addr::new(
                10,
                ((ip_idx >> 16) & 0xff) as u8,
                ((ip_idx >> 8) & 0xff) as u8,
                (ip_idx & 0xff) as u8,
            );
            let ttl = if i == 2500 { 17 } else { 120 };
            huge_resp.add_answer(Record::from_rdata(qname.clone(), ttl, RData::A(A(ip))));
        }
        let mut visited = Vec::new();
        let mut hops = 0;
        match extract_answer_ips(&huge_resp, &qname, RecordType::A, &mut visited, &mut hops) {
            AnswerExtraction::Records { ips, min_ttl } => {
                assert_eq!(ips.len(), MAX_RECORDS_PER_ENTRY);
                assert_eq!(min_ttl, 17);
                let unique: HashSet<IpAddr> = ips.iter().copied().collect();
                assert_eq!(unique.len(), MAX_RECORDS_PER_ENTRY);
            }
            other => panic!("expected capped Records, got {other:?}"),
        }
    }

    #[cfg(not(miri))]
    fn count_open_fds() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("failed to read /proc/self/fd")
            .count()
    }

    #[cfg(not(miri))]
    use rusty_fork::rusty_fork_test;

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// Verifies singleflight coalescing (200 concurrent cold-cache lookups
        /// -> 1 `A` + 1 `AAAA` upstream query), leader early cancellation while
        /// follower waits and succeeds, and full cancellation of all waiters
        /// with zero leaked FDs. Forked so `/proc/self/fd` has zero cross-test
        /// noise.
        #[test]
        fn singleflight_coalescing_leader_cancel_and_all_cancel_fd_hygiene() {
            use hickory_proto::rr::rdata::AAAA;
            use std::cell::Cell;

            let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = std_udp.local_addr().unwrap();

            let cfg = DnsConfig::custom([server_addr])
                .timeout(Duration::from_secs(2))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0);

            let ex = crate::LocalExecutorBuilder::default()
                .dns_config(cfg)
                .make()
                .unwrap();

            ex.run(async move {
                let udp = Rc::new(UdpSocket::from(Socket::from(std_udp)));
                let a_queries = Rc::new(Cell::new(0usize));
                let aaaa_queries = Rc::new(Cell::new(0usize));
                let cancel_all_queries = Rc::new(Cell::new(0usize));

                let udp_task = crate::spawn_local({
                    let udp = Rc::clone(&udp);
                    let a_queries = Rc::clone(&a_queries);
                    let aaaa_queries = Rc::clone(&aaaa_queries);
                    let cancel_all_queries = Rc::clone(&cancel_all_queries);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let qname = q.name.to_ascii().to_ascii_lowercase();
                            if qname == "cancel-all.sf.test." {
                                cancel_all_queries.set(cancel_all_queries.get() + 1);
                                continue;
                            }
                            if qname == "coalesce.sf.test." {
                                match q.query_type {
                                    RecordType::A => a_queries.set(a_queries.get() + 1),
                                    RecordType::AAAA => aaaa_queries.set(aaaa_queries.get() + 1),
                                    _ => {}
                                }
                            }
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(60)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                match q.query_type {
                                    RecordType::A => {
                                        resp.add_answer(Record::from_rdata(
                                            q.name.clone(),
                                            60,
                                            RData::A(A(Ipv4Addr::new(127, 0, 0, 71))),
                                        ));
                                    }
                                    RecordType::AAAA => {
                                        resp.add_answer(Record::from_rdata(
                                            q.name.clone(),
                                            60,
                                            RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
                                        ));
                                    }
                                    _ => {}
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let mut tasks = Vec::with_capacity(200);
                for _ in 0..200 {
                    tasks.push(crate::spawn_local(async {
                        lookup_host("coalesce.sf.test:8080")
                            .await
                            .unwrap()
                            .collect::<Vec<_>>()
                    }));
                }
                for task in tasks {
                    let addrs = task.await;
                    assert_eq!(
                        addrs,
                        vec![
                            SocketAddr::from((Ipv6Addr::LOCALHOST, 8080)),
                            SocketAddr::from(([127, 0, 0, 71], 8080)),
                        ]
                    );
                }
                assert_eq!(a_queries.get(), 1, "expected 1 coalesced A query");
                assert_eq!(aaaa_queries.get(), 1, "expected 1 coalesced AAAA query");

                let leader = crate::spawn_local(async {
                    lookup_host("leader-drop.sf.test:80")
                        .await
                        .unwrap()
                        .collect::<Vec<_>>()
                });
                let follower = crate::spawn_local(async {
                    lookup_host("leader-drop.sf.test:80")
                        .await
                        .unwrap()
                        .collect::<Vec<_>>()
                });
                Timer::new(Duration::from_millis(15)).await;
                leader.cancel().await;
                let follower_addrs = follower.await;
                assert_eq!(
                    follower_addrs,
                    vec![
                        SocketAddr::from((Ipv6Addr::LOCALHOST, 80)),
                        SocketAddr::from(([127, 0, 0, 71], 80)),
                    ]
                );

                let baseline_fds = count_open_fds();
                let w1 = crate::spawn_local(async {
                    let _ = lookup_host("cancel-all.sf.test:80").await;
                });
                let w2 = crate::spawn_local(async {
                    let _ = lookup_host("cancel-all.sf.test:80").await;
                });
                let wait_dl = Instant::now() + Duration::from_secs(2);
                while cancel_all_queries.get() < 2 {
                    assert!(Instant::now() < wait_dl, "queries never reached mock");
                    Timer::new(Duration::from_millis(2)).await;
                }
                w1.cancel().await;
                w2.cancel().await;
                let fd_dl = Instant::now() + Duration::from_secs(2);
                while count_open_fds() != baseline_fds && Instant::now() < fd_dl {
                    Timer::new(Duration::from_millis(5)).await;
                }
                assert_eq!(
                    count_open_fds(),
                    baseline_fds,
                    "dropping all singleflight waiters leaked FDs"
                );

                udp_task.cancel().await;
            });
        }
    }

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// Verifies that 200 concurrent distinct uncached lookups (400 UDP
        /// exchanges) and 400 concurrent lookups of one name both succeed with
        /// zero `EMFILE` under a tight `RLIMIT_NOFILE` budget, enforced by the
        /// shard-local socket concurrency semaphore and singleflight.
        #[test]
        fn concurrent_dns_under_tight_rlimit_nofile_never_emfiles() {
            let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = std_udp.local_addr().unwrap();

            let cfg = DnsConfig::custom([server_addr])
                .timeout(Duration::from_secs(5))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0);

            let ex = crate::LocalExecutorBuilder::default()
                .dns_config(cfg)
                .make()
                .unwrap();

            ex.run(async move {
                let udp = Rc::new(UdpSocket::from(Socket::from(std_udp)));
                let udp_task = crate::spawn_local({
                    let udp = Rc::clone(&udp);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(5)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                assert_eq!(
                    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                    0
                );
                let open_now = count_open_fds() as libc::rlim_t;
                let tight_cur = (open_now + 96).min(limit.rlim_max);
                assert_eq!(
                    unsafe {
                        libc::setrlimit(
                            libc::RLIMIT_NOFILE,
                            &libc::rlimit {
                                rlim_cur: tight_cur,
                                rlim_max: limit.rlim_max,
                            },
                        )
                    },
                    0
                );

                let mut distinct_tasks = Vec::with_capacity(200);
                for i in 0..200 {
                    distinct_tasks.push(crate::spawn_local(async move {
                        lookup_host(format!("distinct-{i}.nofile.test:80"))
                            .await
                            .unwrap()
                            .collect::<Vec<_>>()
                    }));
                }
                for task in distinct_tasks {
                    assert_eq!(task.await, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                }

                let mut same_tasks = Vec::with_capacity(400);
                for _ in 0..400 {
                    same_tasks.push(crate::spawn_local(async {
                        lookup_host("same.nofile.test:80")
                            .await
                            .unwrap()
                            .collect::<Vec<_>>()
                    }));
                }
                for task in same_tasks {
                    assert_eq!(task.await, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                }

                udp_task.cancel().await;
            });
        }
    }

    /// Verifies that loading and parsing a 200,000-line `/etc/hosts` file runs
    /// off the executor thread on `spawn_blocking` (proving `HostsTable::parse`
    /// runs on a distinct OS thread, a sibling 1 ms ticker keeps firing during
    /// the load, and executor thread CPU time stays under half of wall-clock
    /// time), coalesces concurrent shard reloads, and shares the resulting
    /// `Arc<HostsTable>` with a second executor with zero additional parses.
    #[cfg(not(miri))]
    #[test]
    fn large_hosts_file_loads_off_executor_coalesced_and_shared_across_executors() {
        use std::io::Write;
        use std::sync::atomic::Ordering;

        let dir = std::env::temp_dir().join(format!(
            "glommio-dns-large-hosts-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolv_path = dir.join("resolv.conf");
        let hosts_path = dir.join("hosts");

        std::fs::write(&resolv_path, "nameserver 127.0.0.1\n").unwrap();
        {
            let file = std::fs::File::create(&hosts_path).unwrap();
            let mut writer = std::io::BufWriter::with_capacity(128 * 1024, file);
            for i in 0..200_000u32 {
                writeln!(
                    writer,
                    "10.{}.{}.{} host-{i}.bulk.local",
                    (i >> 16) & 0xff,
                    (i >> 8) & 0xff,
                    i & 0xff
                )
                .unwrap();
            }
            writer.flush().unwrap();
        }

        let parse_counter = hosts_parse_counter_for(&hosts_path);
        let parses_before = parse_counter.load(Ordering::Relaxed);

        let first_table = {
            let resolv_path = resolv_path.clone();
            let hosts_path = hosts_path.clone();
            let ex1 = crate::LocalExecutorBuilder::default().make().unwrap();
            ex1.run(async move {
                let executor_tid = std::thread::current().id();
                let resolver = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                    DnsConfig::system(),
                    resolv_path,
                    hosts_path.clone(),
                    Duration::from_secs(60),
                )));

                let stop_ticker = Rc::new(std::cell::Cell::new(false));
                let ticks = Rc::new(std::cell::Cell::new(0usize));

                let ticker = crate::spawn_local({
                    let stop_ticker = Rc::clone(&stop_ticker);
                    let ticks = Rc::clone(&ticks);
                    async move {
                        while !stop_ticker.get() {
                            Timer::new(Duration::from_millis(1)).await;
                            ticks.set(ticks.get() + 1);
                        }
                    }
                });

                Timer::new(Duration::from_millis(3)).await;
                let ticks_before = ticks.get();

                let cpu_before = thread_cpu_time();
                let t0 = Instant::now();
                let mut reload_tasks = Vec::with_capacity(8);
                for _ in 0..8 {
                    let r = Rc::clone(&resolver);
                    reload_tasks.push(crate::spawn_local(
                        async move { prepare_lookup(&r, t0).await },
                    ));
                }
                let mut cfgs = Vec::with_capacity(8);
                for task in reload_tasks {
                    cfgs.push(task.await);
                }
                let wall_elapsed = t0.elapsed();
                let cpu_used = thread_cpu_time().saturating_sub(cpu_before);
                let ticks_during = ticks.get().saturating_sub(ticks_before);

                stop_ticker.set(true);
                ticker.await;

                assert_eq!(
                    resolver.borrow().blocking_reloads,
                    1,
                    "8 concurrent reloads on the same shard must coalesce into 1 blocking load"
                );
                let parse_tid = last_hosts_parse_thread_id(&hosts_path)
                    .expect("200k-line hosts load must record the thread running HostsTable::parse");
                assert_ne!(
                    parse_tid, executor_tid,
                    "200k-line HostsTable::parse must run on a blocking worker thread, not the executor thread"
                );
                assert!(
                    ticks_during >= 10,
                    "sibling 1ms ticker must keep firing while 200k-line hosts parse runs off-executor (ticks_during={ticks_during}, total_ticks={}, wall={wall_elapsed:?})",
                    ticks.get()
                );
                assert!(
                    cpu_used < wall_elapsed / 2,
                    "200k-line hosts load burned {cpu_used:?} executor thread CPU over {wall_elapsed:?} wall time (expected < half of wall time)"
                );

                let table = Arc::clone(cfgs[0].hosts.as_ref().unwrap());
                for cfg in &cfgs[1..] {
                    assert!(Rc::ptr_eq(&cfgs[0], cfg));
                }
                assert_eq!(
                    table.lookup(&Name::from_ascii("host-199999.bulk.local.").unwrap()),
                    Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(10, 3, 13, 63)), 0)][..])
                );
                table
            })
        };

        let parses_after_ex1 = parse_counter.load(Ordering::Relaxed);
        assert_eq!(
            parses_after_ex1 - parses_before,
            1,
            "first executor must parse the 200k-line hosts file exactly once"
        );

        let second_table = {
            let resolv_path = resolv_path.clone();
            let hosts_path = hosts_path.clone();
            let ex2 = crate::LocalExecutorBuilder::default().make().unwrap();
            ex2.run(async move {
                let resolver = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                    DnsConfig::system(),
                    resolv_path,
                    hosts_path,
                    Duration::from_secs(60),
                )));
                let cfg = prepare_lookup(&resolver, Instant::now()).await;
                Arc::clone(cfg.hosts.as_ref().unwrap())
            })
        };

        let parses_after_ex2 = parse_counter.load(Ordering::Relaxed);
        assert_eq!(
            parses_after_ex2 - parses_after_ex1,
            0,
            "second executor's first lookup on the same hosts file must reuse shared Arc without re-parsing"
        );
        assert!(
            Arc::ptr_eq(&first_table, &second_table),
            "both executors must share the exact same Arc<HostsTable> allocation"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies connected UDP instant `ECONNREFUSED` failure and failover
    /// (< 50 ms on closed loopback port instead of waiting 500 ms × 2), as well
    /// as `MSG_TRUNC` TCP fallback on a > 4,096 B UDP reply without `TC=1`.
    #[cfg(not(miri))]
    #[test]
    fn connected_udp_instant_econnrefused_failover_and_msg_trunc_tcp_fallback() {
        use std::cell::Cell;

        let ephemeral = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let closed_addr = ephemeral.local_addr().unwrap();
        drop(ephemeral);

        let ex_closed = crate::LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([closed_addr])
                    .timeout(Duration::from_millis(500))
                    .attempts(2)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap();
        ex_closed.run(async move {
            let start = Instant::now();
            let err = lookup_host("closed-ns.test:80").await.err().unwrap();
            let elapsed = start.elapsed();
            let io_err: io::Error = err.into();
            assert_eq!(io_err.kind(), io::ErrorKind::ConnectionRefused);
            assert_eq!(
                io_err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Unreachable {
                    server: closed_addr,
                })
            );
            assert!(
                elapsed < Duration::from_millis(50),
                "closed loopback UDP port should fail immediately via ECONNREFUSED, took {elapsed:?}"
            );
        });

        let mut bound_pair = None;
        for _ in 0..32 {
            let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = u.local_addr().unwrap();
            if let Ok(t) = std::net::TcpListener::bind(addr) {
                bound_pair = Some((u, t, addr));
                break;
            }
        }
        let (std_udp, std_tcp, live_addr) = bound_pair.expect("failed to bind UDP+TCP test port");

        let ex_live = crate::LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([closed_addr, live_addr])
                    .timeout(Duration::from_millis(500))
                    .attempts(2)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap();

        ex_live.run(async move {
            let udp = UdpSocket::from(Socket::from(std_udp));
            let tcp = mock_tcp_listener(std_tcp);
            let tcp_hits = Rc::new(Cell::new(0usize));

            let build_oversized_response = |req: &Message| -> Vec<u8> {
                let q = req.queries[0].clone();
                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                resp.add_query(q.clone());
                resp.metadata.truncation = false;
                if q.query_type == RecordType::A {
                    for i in 1..=280u16 {
                        let ip = Ipv4Addr::new(10, 42, (i >> 8) as u8, (i & 0xff) as u8);
                        resp.add_answer(Record::from_rdata(q.name.clone(), 60, RData::A(A(ip))));
                    }
                }
                resp.to_vec().unwrap()
            };

            let udp_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let qname = q.name.to_ascii().to_ascii_lowercase();
                    if qname == "msgtrunc.test." && q.query_type == RecordType::A {
                        let wire = build_oversized_response(&req);
                        assert!(
                            wire.len() > UDP_RECV_BUF_SIZE,
                            "test packet must exceed UDP_RECV_BUF_SIZE ({} <= {UDP_RECV_BUF_SIZE})",
                            wire.len()
                        );
                        let _ = udp.send_to(&wire, peer).await;
                        continue;
                    }
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if qname == "fast-failover.test." && q.query_type == RecordType::A {
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(127, 0, 0, 88))),
                        ));
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let tcp_task = crate::spawn_local({
                let tcp_hits = Rc::clone(&tcp_hits);
                async move {
                    loop {
                        let Ok(mut stream) = tcp.accept().await else {
                            break;
                        };
                        let mut len_buf = [0u8; 2];
                        if stream.read_exact(&mut len_buf).await.is_err() {
                            continue;
                        }
                        let len = u16::from_be_bytes(len_buf) as usize;
                        let mut req_buf = vec![0u8; len];
                        if stream.read_exact(&mut req_buf).await.is_err() {
                            continue;
                        }
                        let Ok(req) = Message::from_vec(&req_buf) else {
                            continue;
                        };
                        tcp_hits.set(tcp_hits.get() + 1);
                        let wire = build_oversized_response(&req);
                        let mut framed = Vec::with_capacity(2 + wire.len());
                        framed.extend_from_slice(&(wire.len() as u16).to_be_bytes());
                        framed.extend_from_slice(&wire);
                        let _ = stream.write_all(&framed).await;
                    }
                }
            });

            let start = Instant::now();
            let addrs: Vec<SocketAddr> = lookup_host("fast-failover.test:80")
                .await
                .unwrap()
                .collect();
            let elapsed = start.elapsed();
            assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 88], 80))]);
            assert!(
                elapsed < Duration::from_millis(50),
                "dead NS1 + live NS2 should fail over immediately via ECONNREFUSED, took {elapsed:?}"
            );

            let trunc_addrs: Vec<SocketAddr> =
                lookup_host("msgtrunc.test:443").await.unwrap().collect();
            assert_eq!(trunc_addrs.len(), MAX_RECORDS_PER_ENTRY);
            assert_eq!(trunc_addrs[0], SocketAddr::from(([10, 42, 0, 1], 443)));
            assert_eq!(
                tcp_hits.get(),
                1,
                "oversized UDP packet without TC=1 must fall back to TCP via MSG_TRUNC"
            );

            udp_task.cancel().await;
            tcp_task.cancel().await;
        });
    }

    /// Verifies RFC 6761 `localhost` / `*.localhost` zero-query loopback
    /// resolution, WHATWG "ends in a number" rejection vs valid domain
    /// acceptance against a mock DNS with search list, `SERVFAIL` search
    /// continuation, all four structured `DnsError` variants via `lookup_host`,
    /// and the whole-lookup CNAME chain deadline.
    #[cfg(not(miri))]
    #[test]
    fn localhost_whatwg_servfail_search_dns_errors_and_whole_cname_deadline() {
        use std::cell::Cell;

        let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mock_addr = std_udp.local_addr().unwrap();

        let ex_search = crate::LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([mock_addr])
                    .timeout(Duration::from_millis(200))
                    .attempts(1)
                    .search_domains(["a.test", "b.test", "corp.example"])
                    .ndots(1)
                    .use_hosts_file(false)
                    .cache_capacity(0),
            )
            .make()
            .unwrap();

        ex_search.run(async move {
            let udp = Rc::new(UdpSocket::from(Socket::from(std_udp)));
            let queries_seen = Rc::new(Cell::new(0usize));

            let udp_task = crate::spawn_local({
                let udp = Rc::clone(&udp);
                let queries_seen = Rc::clone(&queries_seen);
                async move {
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        queries_seen.set(queries_seen.get() + 1);
                        let q = req.queries[0].clone();
                        let qname = q.name.to_ascii().to_ascii_lowercase();

                        if qname == "blackhole.err.test." {
                            continue;
                        }
                        if let Some(idx_str) = qname
                            .strip_prefix("slowcname")
                            .and_then(|s| s.strip_suffix(".test."))
                        {
                            if let Ok(idx) = idx_str.parse::<usize>() {
                                let udp_reply = Rc::clone(&udp);
                                crate::spawn_local(async move {
                                    Timer::new(Duration::from_millis(180)).await;
                                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                    resp.add_query(q.clone());
                                    if idx < MAX_CNAME_HOPS {
                                        resp.add_answer(Record::from_rdata(
                                            q.name.clone(),
                                            60,
                                            RData::CNAME(CNAME(
                                                Name::from_ascii(format!(
                                                    "slowcname{}.test.",
                                                    idx + 1
                                                ))
                                                .unwrap(),
                                            )),
                                        ));
                                    } else if q.query_type == RecordType::A {
                                        resp.add_answer(Record::from_rdata(
                                            q.name.clone(),
                                            60,
                                            RData::A(A(Ipv4Addr::LOCALHOST)),
                                        ));
                                    }
                                    let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                                })
                                .detach();
                                continue;
                            }
                        }

                        let mut resp = Message::response(req.metadata.id, OpCode::Query);
                        resp.add_query(q.clone());
                        match qname.as_str() {
                            "host.a.test." | "only-servfail.err.test." => {
                                resp.metadata.response_code = ResponseCode::ServFail;
                            }
                            "host.b.test." => {
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                            }
                            "nx.err.test." => {
                                resp.metadata.response_code = ResponseCode::NXDomain;
                            }
                            _ => {
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
                                    ));
                                }
                            }
                        }
                        let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                    }
                }
            });

            let expected_lb = vec![
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80)),
                SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 80, 0, 0)),
            ];
            for lh in [
                "localhost",
                "LOCALHOST",
                "localhost.",
                "foo.localhost",
                "a.b.localhost.",
            ] {
                let got: Vec<SocketAddr> = lookup_host((lh, 80)).await.unwrap().collect();
                assert_eq!(got, expected_lb, "RFC 6761 loopback mismatch for {lh:?}");
            }
            assert_eq!(
                queries_seen.get(),
                0,
                "RFC 6761 localhost and *.localhost must send 0 upstream DNS queries"
            );

            for rejected in [
                "127.1",
                "0x7f.0.0.1",
                "2130706433",
                "1.2.3.4.5",
                "127.0.0.1.",
                "0x",
                "0177.0.0.1",
            ] {
                let err = lookup_host((rejected, 80)).await.err().unwrap();
                let io_err: io::Error = err.into();
                assert_eq!(
                    io_err.kind(),
                    io::ErrorKind::InvalidInput,
                    "expected InvalidInput for {rejected:?}"
                );
            }
            let colon_err: io::Error = lookup_host("::1:1").await.err().unwrap().into();
            assert_eq!(colon_err.kind(), io::ErrorKind::InvalidInput);

            let lit: Vec<SocketAddr> = lookup_host(("127.0.0.1", 80)).await.unwrap().collect();
            assert_eq!(lit, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
            assert_eq!(
                queries_seen.get(),
                0,
                "rejected numeric forms and canonical IPv4 literal must send 0 DNS queries"
            );

            for valid_name in ["1password.com", "3m.com", "123.example.com", "example.com."] {
                let before = queries_seen.get();
                let resolved: Vec<SocketAddr> =
                    lookup_host((valid_name, 443)).await.unwrap().collect();
                assert_eq!(resolved, vec![SocketAddr::from(([203, 0, 113, 9], 443))]);
                assert!(
                    queries_seen.get() > before,
                    "valid domain {valid_name:?} must reach mock DNS"
                );
            }

            let searched: Vec<SocketAddr> = lookup_host(("host", 80)).await.unwrap().collect();
            assert_eq!(
                searched,
                vec![SocketAddr::from(([127, 0, 0, 1], 80))],
                "SERVFAIL on host.a.test must continue search to host.b.test"
            );

            let no_rec_err: io::Error = lookup_host("nx.err.test.:80")
                .await
                .err()
                .unwrap()
                .into();
            assert_eq!(
                no_rec_err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoRecords)
            );

            let srv_err: io::Error = lookup_host("only-servfail.err.test.:80")
                .await
                .err()
                .unwrap()
                .into();
            assert_eq!(
                srv_err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::ServerFailure {
                    server: mock_addr,
                    rcode: u16::from(ResponseCode::ServFail),
                })
            );

            let timeout_err: io::Error = lookup_host("blackhole.err.test.:80")
                .await
                .err()
                .unwrap()
                .into();
            assert_eq!(timeout_err.kind(), io::ErrorKind::TimedOut);
            assert!(timeout_err.raw_os_error().is_none());
            assert_eq!(
                timeout_err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Timeout)
            );

            let cname_start = Instant::now();
            let cname_err: io::Error = lookup_host("slowcname0.test.:80")
                .await
                .err()
                .unwrap()
                .into();
            let cname_elapsed = cname_start.elapsed();
            assert_eq!(cname_err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(
                cname_err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::Timeout)
            );
            assert!(
                cname_elapsed >= Duration::from_millis(180)
                    && cname_elapsed < Duration::from_millis(500),
                "8-hop slow CNAME chain must hit whole-lookup ~200ms deadline, not 1.6s (took {cname_elapsed:?})"
            );

            udp_task.cancel().await;
        });

        let ex_empty = crate::LocalExecutorBuilder::default()
            .dns_config(
                DnsConfig::custom([])
                    .timeout(Duration::from_millis(200))
                    .use_hosts_file(false),
            )
            .make()
            .unwrap();
        ex_empty.run(async {
            let err: io::Error = lookup_host("no-ns.test.:80").await.err().unwrap().into();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                err.get_ref().and_then(|e| e.downcast_ref::<DnsError>()),
                Some(&DnsError::NoNameservers)
            );
        });
    }

    #[cfg(not(miri))]
    rusty_fork_test! {
        /// Verifies that 200 concurrent distinct uncached lookups against a
        /// 50 ms mock DNS server suffer zero timeouts under the dynamic
        /// `RLIMIT_NOFILE`- and parallelism-derived per-shard permit cap, and
        /// that under a tight permit cap, semaphore queueing time bounded by
        /// `resolution_deadline` does not consume the per-attempt
        /// `exchange_deadline`.
        #[test]
        fn burst_200_uncached_names_and_permit_wait_does_not_burn_exchange_timeout() {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            let parallelism = std::thread::available_parallelism()
                .map_or(4, |n| n.get() as u64)
                .max(4);
            let desired_cur = (MAX_CONCURRENT_DNS_SOCKETS
                .saturating_mul(4)
                .saturating_mul(parallelism) as libc::rlim_t)
                .max(2048)
                .min(limit.rlim_max);
            if limit.rlim_cur < desired_cur {
                assert_eq!(
                    unsafe {
                        libc::setrlimit(
                            libc::RLIMIT_NOFILE,
                            &libc::rlimit {
                                rlim_cur: desired_cur,
                                rlim_max: limit.rlim_max,
                            },
                        )
                    },
                    0
                );
            }
            let permits = default_dns_socket_permits() as usize;
            let waves = 400_usize.div_ceil(permits);
            let burst_timeout = Duration::from_millis((waves as u64 * 50).max(200) + 250);

            let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = std_udp.local_addr().unwrap();
            let mock_sock = Socket::from(std_udp);
            let _ = mock_sock.set_recv_buffer_size(2 * 1024 * 1024);

            let cfg = DnsConfig::custom([server_addr])
                .timeout(burst_timeout)
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0);

            let ex = crate::LocalExecutorBuilder::default()
                .dns_config(cfg)
                .make()
                .unwrap();

            ex.run(async move {
                let udp = Rc::new(UdpSocket::from(mock_sock));
                let udp_task = crate::spawn_local({
                    let udp = Rc::clone(&udp);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(50)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let mut tasks = Vec::with_capacity(200);
                for i in 0..200 {
                    tasks.push(crate::spawn_local(async move {
                        lookup_host(format!("burst-{i}.permit.test:80"))
                            .await
                            .map(|it| it.collect::<Vec<_>>())
                    }));
                }
                let mut timeouts = 0usize;
                for task in tasks {
                    match task.await {
                        Ok(addrs) => {
                            assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                        }
                        Err(_) => {
                            timeouts += 1;
                        }
                    }
                }
                assert_eq!(
                    timeouts, 0,
                    "200 distinct uncached lookups against 50ms mock DNS must suffer 0 timeouts"
                );

                udp_task.cancel().await;
            });

            let open_now = count_open_fds() as libc::rlim_t;
            let tight_cur = (open_now + 32).min(64).min(limit.rlim_max);
            assert_eq!(
                unsafe {
                    libc::setrlimit(
                        libc::RLIMIT_NOFILE,
                        &libc::rlimit {
                            rlim_cur: tight_cur,
                            rlim_max: limit.rlim_max,
                        },
                    )
                },
                0
            );
            assert_eq!(default_dns_socket_permits(), MIN_CONCURRENT_DNS_SOCKETS);

            let std_udp2 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr2 = std_udp2.local_addr().unwrap();

            let cfg2 = DnsConfig::custom([server_addr2])
                .timeout(Duration::from_millis(120))
                .attempts(3)
                .use_hosts_file(false)
                .cache_capacity(0);

            let ex2 = crate::LocalExecutorBuilder::default()
                .dns_config(cfg2)
                .make()
                .unwrap();

            ex2.run(async move {
                let udp = Rc::new(UdpSocket::from(Socket::from(std_udp2)));
                let udp_task = crate::spawn_local({
                    let udp = Rc::clone(&udp);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(80)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                let mut tasks = Vec::with_capacity(6);
                for i in 0..6 {
                    tasks.push(crate::spawn_local(async move {
                        lookup_host(format!("queued-{i}.permit.test:80"))
                            .await
                            .unwrap()
                            .collect::<Vec<_>>()
                    }));
                }
                for task in tasks {
                    assert_eq!(task.await, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                }

                udp_task.cancel().await;
            });
        }

        /// Under a tight `RLIMIT_NOFILE` of `1024`, 8 concurrent executors
        /// each issuing 100 distinct cold lookups against a delayed (30 ms)
        /// local mock DNS server must complete with zero `EMFILE` failures and
        /// zero errors overall.
        #[test]
        fn multi_executor_dns_under_tight_rlimit_nofile_zero_emfile() {
            use std::sync::atomic::{AtomicBool, Ordering};

            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            let tight_cur = (1024 as libc::rlim_t).min(limit.rlim_max);
            assert_eq!(
                unsafe {
                    libc::setrlimit(
                        libc::RLIMIT_NOFILE,
                        &libc::rlimit {
                            rlim_cur: tight_cur,
                            rlim_max: limit.rlim_max,
                        },
                    )
                },
                0
            );

            let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = std_udp.local_addr().unwrap();
            let mock_sock = Socket::from(std_udp);
            let _ = mock_sock.set_recv_buffer_size(4 * 1024 * 1024);
            let _ = mock_sock.set_send_buffer_size(4 * 1024 * 1024);

            let stop = Arc::new(AtomicBool::new(false));
            let stop_server = Arc::clone(&stop);
            let server_thread = std::thread::spawn(move || {
                let server_ex = crate::LocalExecutorBuilder::default()
                    .ring_depth(128)
                    .make()
                    .unwrap();
                server_ex.run(async move {
                    let udp = Rc::new(UdpSocket::from(mock_sock));
                    let mut buf = [0u8; 2048];
                    loop {
                        let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                            break;
                        };
                        if stop_server.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(req) = Message::from_vec(&buf[..n]) else {
                            continue;
                        };
                        let q = req.queries[0].clone();
                        let udp_reply = Rc::clone(&udp);
                        crate::spawn_local(async move {
                            Timer::new(Duration::from_millis(30)).await;
                            let mut resp = Message::response(req.metadata.id, OpCode::Query);
                            resp.add_query(q.clone());
                            if q.query_type == RecordType::A {
                                resp.add_answer(Record::from_rdata(
                                    q.name.clone(),
                                    60,
                                    RData::A(A(Ipv4Addr::LOCALHOST)),
                                ));
                            }
                            let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                        })
                        .detach();
                    }
                });
            });

            let cfg = DnsConfig::custom([server_addr])
                .timeout(Duration::from_secs(5))
                .attempts(2)
                .use_hosts_file(false)
                .cache_capacity(0);

            let pool = crate::LocalExecutorPoolBuilder::new(crate::PoolPlacement::Unbound(8))
                .ring_depth(128)
                .dns_config(cfg)
                .on_all_shards(|| async move {
                    let shard_id = crate::executor().id();
                    let mut tasks = Vec::with_capacity(100);
                    for i in 0..100 {
                        tasks.push(crate::spawn_local(async move {
                            lookup_host(format!("s{shard_id}-cold-{i}.multi.test:80"))
                                .await
                                .map(|it| it.collect::<Vec<_>>())
                        }));
                    }
                    let mut emfiles = 0usize;
                    let mut other_errs = 0usize;
                    for task in tasks {
                        match task.await {
                            Ok(addrs) => {
                                assert_eq!(addrs, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                            }
                            Err(err) => {
                                let io_err: io::Error = err.into();
                                if io_err.raw_os_error() == Some(libc::EMFILE) {
                                    emfiles += 1;
                                } else {
                                    other_errs += 1;
                                }
                            }
                        }
                    }
                    (emfiles, other_errs)
                })
                .unwrap();

            for res in pool.join_all() {
                let (emfiles, other_errs) = res.unwrap();
                assert_eq!(emfiles, 0, "multi-executor DNS burst must suffer 0 EMFILE");
                assert_eq!(
                    other_errs, 0,
                    "multi-executor DNS burst must suffer 0 errors"
                );
            }

            stop.store(true, Ordering::Release);
            if let Ok(wake) = std::net::UdpSocket::bind("127.0.0.1:0") {
                let _ = wake.send_to(&[0u8; 1], server_addr);
            }
            server_thread.join().unwrap();
        }

        /// Verifies that transient `EMFILE` inside `bind_connected_udp` (when
        /// fewer spare FDs exist than `MIN_CONCURRENT_DNS_SOCKETS`) is handled
        /// as backpressure with short retries and succeeds with zero errors,
        /// whereas persistent 0-spare-FD exhaustion past `resolution_deadline`
        /// returns raw `EMFILE` without wrapping it as `DnsError::Unreachable`.
        #[test]
        fn dns_emfile_backpressure_recovers_and_exhausted_deadline_preserves_raw_emfile() {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

            let mut orig_limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig_limit) },
                0
            );
            let set_spare_fds = |spare: usize| {
                let new_cur = if spare == 0 {
                    let probe = unsafe { libc::dup(0) };
                    assert!(probe >= 0, "dup(0) failed: {}", io::Error::last_os_error());
                    assert_eq!(unsafe { libc::close(probe) }, 0);
                    probe as libc::rlim_t
                } else {
                    let mut probes: Vec<OwnedFd> = Vec::with_capacity(spare);
                    for _ in 0..spare {
                        let fd = unsafe { libc::dup(0) };
                        assert!(fd >= 0, "dup(0) failed: {}", io::Error::last_os_error());
                        probes.push(unsafe { OwnedFd::from_raw_fd(fd) });
                    }
                    let max_fd = probes.iter().map(AsRawFd::as_raw_fd).max().unwrap();
                    drop(probes);
                    (max_fd + 1) as libc::rlim_t
                };
                assert_eq!(
                    unsafe {
                        libc::setrlimit(
                            libc::RLIMIT_NOFILE,
                            &libc::rlimit {
                                rlim_cur: new_cur,
                                rlim_max: orig_limit.rlim_max,
                            },
                        )
                    },
                    0
                );
            };

            let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr = std_udp.local_addr().unwrap();

            let cfg = DnsConfig::custom([server_addr])
                .timeout(Duration::from_secs(2))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0);

            let ex = crate::LocalExecutorBuilder::default()
                .dns_config(cfg)
                .make()
                .unwrap();

            ex.run(async move {
                let udp = Rc::new(UdpSocket::from(Socket::from(std_udp)));
                let udp_task = crate::spawn_local({
                    let udp = Rc::clone(&udp);
                    async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                                break;
                            };
                            let Ok(req) = Message::from_vec(&buf[..n]) else {
                                continue;
                            };
                            let q = req.queries[0].clone();
                            let udp_reply = Rc::clone(&udp);
                            crate::spawn_local(async move {
                                Timer::new(Duration::from_millis(25)).await;
                                let mut resp = Message::response(req.metadata.id, OpCode::Query);
                                resp.add_query(q.clone());
                                if q.query_type == RecordType::A {
                                    resp.add_answer(Record::from_rdata(
                                        q.name.clone(),
                                        60,
                                        RData::A(A(Ipv4Addr::LOCALHOST)),
                                    ));
                                }
                                let _ = udp_reply.send_to(&resp.to_vec().unwrap(), peer).await;
                            })
                            .detach();
                        }
                    }
                });

                set_spare_fds(2);

                let mut tasks = Vec::with_capacity(12);
                for i in 0..12 {
                    tasks.push(crate::spawn_local(async move {
                        lookup_host(format!("emfile-recover-{i}.test:80"))
                            .await
                            .unwrap()
                            .collect::<Vec<_>>()
                    }));
                }
                for task in tasks {
                    assert_eq!(task.await, vec![SocketAddr::from(([127, 0, 0, 1], 80))]);
                }

                udp_task.cancel().await;
            });

            assert_eq!(
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &orig_limit) },
                0
            );

            let std_udp2 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server_addr2 = std_udp2.local_addr().unwrap();
            let cfg2 = DnsConfig::custom([server_addr2])
                .timeout(Duration::from_millis(40))
                .attempts(1)
                .use_hosts_file(false)
                .cache_capacity(0);
            let ex2 = crate::LocalExecutorBuilder::default()
                .dns_config(cfg2)
                .make()
                .unwrap();

            ex2.run(async move {
                set_spare_fds(0);

                let err: io::Error = lookup_host("zero-fd-emfile.test:80")
                    .await
                    .err()
                    .expect("0 spare FDs must fail")
                    .into();
                assert_eq!(
                    err.raw_os_error(),
                    Some(libc::EMFILE),
                    "persistent EMFILE at deadline must preserve raw EMFILE, got {err:?}"
                );
                assert!(
                    err.get_ref()
                        .and_then(|e| e.downcast_ref::<DnsError>())
                        .is_none(),
                    "EMFILE must not be wrapped as DnsError::Unreachable, got {err:?}"
                );
            });
            drop(std_udp2);
        }
    }

    /// Verifies stale-while-revalidate background reload: once a resolver has
    /// loaded its initial configuration, an expired cooldown schedules the
    /// reload in the background and a cached lookup returns in `< 50 ms`
    /// without waiting behind a 300 ms job occupying `spawn_blocking`.
    #[cfg(not(miri))]
    #[test]
    fn stale_while_revalidate_does_not_block_behind_busy_blocking_pool() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let std_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = std_udp.local_addr().unwrap();

        let cfg = DnsConfig::custom([server_addr])
            .timeout(Duration::from_secs(2))
            .attempts(1)
            .use_hosts_file(true)
            .cache_capacity(128);

        let ex = crate::LocalExecutorBuilder::default()
            .dns_config(cfg)
            .make()
            .unwrap();

        ex.run(async move {
            let udp = UdpSocket::from(Socket::from(std_udp));
            let udp_task = crate::spawn_local(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, peer)) = udp.recv_from(&mut buf).await else {
                        break;
                    };
                    let Ok(req) = Message::from_vec(&buf[..n]) else {
                        continue;
                    };
                    let q = req.queries[0].clone();
                    let mut resp = Message::response(req.metadata.id, OpCode::Query);
                    resp.add_query(q.clone());
                    if q.query_type == RecordType::A {
                        resp.add_answer(Record::from_rdata(
                            q.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(127, 0, 0, 77))),
                        ));
                    }
                    let _ = udp.send_to(&resp.to_vec().unwrap(), peer).await;
                }
            });

            let first: Vec<SocketAddr> = lookup_host("swr-cached.test:80")
                .await
                .unwrap()
                .collect();
            assert_eq!(first, vec![SocketAddr::from(([127, 0, 0, 77], 80))]);

            let resolver = crate::executor::try_dns_resolver().unwrap();
            resolver.borrow_mut().last_system_check =
                Some(Instant::now() - SYSTEM_RELOAD_COOLDOWN - Duration::from_secs(1));

            let started = Arc::new(AtomicBool::new(false));
            let started_bg = Arc::clone(&started);
            let blocker = crate::spawn_local(async move {
                crate::executor()
                    .spawn_blocking(move || {
                        started_bg.store(true, Ordering::Release);
                        std::thread::sleep(Duration::from_millis(300));
                    })
                    .await;
            });

            let wait_dl = Instant::now() + Duration::from_secs(2);
            while !started.load(Ordering::Acquire) {
                assert!(Instant::now() < wait_dl, "blocking job never started");
                Timer::new(Duration::from_millis(1)).await;
            }

            let lookup_start = Instant::now();
            let cached: Vec<SocketAddr> = lookup_host("swr-cached.test:80")
                .await
                .unwrap()
                .collect();
            let elapsed = lookup_start.elapsed();

            assert_eq!(cached, vec![SocketAddr::from(([127, 0, 0, 77], 80))]);
            assert!(
                elapsed < Duration::from_millis(50),
                "cached lookup waited behind 300ms blocking job during stale-while-revalidate: took {elapsed:?}"
            );
            assert!(
                resolver.borrow().bg_reload.is_some(),
                "expected expired cooldown to schedule a background reload"
            );

            blocker.await;
            wait_bg_reload_done(&resolver).await;
            udp_task.cancel().await;
        });
    }

    /// Verifies that permission-denied (`mode 000`) and directory-at-path
    /// (`EISDIR`) `TransientError`s still advance `last_system_check` so 50
    /// cached lookups within cooldown trigger at most 1 blocking reload.
    #[cfg(not(miri))]
    #[test]
    fn transient_permission_and_dir_errors_respect_reload_cooldown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "glommio-dns-transient-cooldown-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolv_path = dir.join("resolv.conf");
        let hosts_path = dir.join("hosts");

        std::fs::write(&resolv_path, "nameserver 192.0.2.10\n").unwrap();
        std::fs::write(&hosts_path, "127.0.0.1 perm-test.local\n").unwrap();

        let dir_for_cleanup = dir.clone();
        let resolv_for_cleanup = resolv_path.clone();
        crate::LocalExecutor::default().run(async move {
            let t0 = Instant::now();
            let cooldown = Duration::from_secs(5);
            let resolver = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                DnsConfig::system(),
                resolv_path.clone(),
                hosts_path.clone(),
                cooldown,
            )));

            let initial = prepare_lookup(&resolver, t0).await;
            assert_eq!(initial.nameservers, vec!["192.0.2.10:53".parse().unwrap()]);

            let is_root = unsafe { libc::geteuid() == 0 };
            let mut next_ts = t0 + cooldown;
            if !is_root {
                std::fs::set_permissions(&resolv_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                let before = resolver.borrow().blocking_reloads;
                let _ = prepare_lookup(&resolver, next_ts).await;
                wait_bg_reload_done(&resolver).await;
                for i in 1..=50u64 {
                    let cfg = prepare_lookup(&resolver, next_ts + Duration::from_millis(i)).await;
                    assert!(Rc::ptr_eq(&initial, &cfg));
                }
                assert_eq!(
                    resolver.borrow().blocking_reloads - before,
                    1,
                    "mode-000 EACCES must respect cooldown across 50 lookups"
                );
                std::fs::set_permissions(&resolv_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                next_ts += cooldown;
            }

            std::fs::remove_file(&hosts_path).unwrap();
            std::fs::create_dir(&hosts_path).unwrap();
            let before_dir = resolver.borrow().blocking_reloads;
            let _ = prepare_lookup(&resolver, next_ts).await;
            wait_bg_reload_done(&resolver).await;
            let after_dir = prepare_lookup(&resolver, next_ts).await;
            assert_eq!(
                after_dir.nameservers,
                vec!["192.0.2.10:53".parse().unwrap()]
            );
            assert_eq!(
                after_dir
                    .hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("perm-test.local.").unwrap()),
                Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)][..])
            );
            for i in 1..=50u64 {
                let cfg = prepare_lookup(&resolver, next_ts + Duration::from_millis(i)).await;
                assert!(Rc::ptr_eq(&after_dir, &cfg));
            }
            assert_eq!(
                resolver.borrow().blocking_reloads - before_dir,
                1,
                "directory-at-path EISDIR must respect cooldown across 50 lookups"
            );
        });

        let _ =
            std::fs::set_permissions(&resolv_for_cleanup, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(&dir_for_cleanup);
    }

    /// Verifies that superseding a 200,000-line `/etc/hosts` table does not
    /// drop the old `Arc<HostsTable>` on the executor thread during reload
    /// (`strong_count` remains `>= 1` in `SHARED_HOSTS.retired` while the
    /// shard swaps, keeping executor CPU time low) and that the subsequent
    /// blocking reload reaps it off the executor thread.
    #[cfg(not(miri))]
    #[test]
    fn superseded_large_hosts_table_reaped_off_executor_thread() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "glommio-dns-retire-hosts-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolv_path = dir.join("resolv.conf");
        let hosts_path = dir.join("hosts");
        let hosts_tmp = dir.join("hosts.new");

        std::fs::write(&resolv_path, "nameserver 127.0.0.1\n").unwrap();
        {
            let file = std::fs::File::create(&hosts_path).unwrap();
            let mut writer = std::io::BufWriter::with_capacity(128 * 1024, file);
            for i in 0..200_000u32 {
                writeln!(
                    writer,
                    "10.{}.{}.{} retire-{i}.bulk.local",
                    (i >> 16) & 0xff,
                    (i >> 8) & 0xff,
                    i & 0xff
                )
                .unwrap();
            }
            writer.flush().unwrap();
        }

        let dir_for_cleanup = dir.clone();
        crate::LocalExecutor::default().run(async move {
            let t0 = Instant::now();
            let cooldown = Duration::from_secs(5);
            let resolver = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                DnsConfig::system(),
                resolv_path,
                hosts_path.clone(),
                cooldown,
            )));

            let cfg1 = prepare_lookup(&resolver, t0).await;
            let old_weak = Arc::downgrade(cfg1.hosts.as_ref().unwrap());
            assert!(old_weak.strong_count() >= 3);
            drop(cfg1);

            std::fs::write(&hosts_tmp, "127.0.0.99 replaced.retire.local\n").unwrap();
            std::fs::rename(&hosts_tmp, &hosts_path).unwrap();

            let cpu_before = thread_cpu_time();
            let _ = prepare_lookup(&resolver, t0 + cooldown).await;
            wait_bg_reload_done(&resolver).await;
            let cpu_used = thread_cpu_time().saturating_sub(cpu_before);

            assert_eq!(
                old_weak.strong_count(),
                1,
                "superseded 200k-line HostsTable must remain retired in SHARED_HOSTS rather than dropping on the executor thread"
            );
            assert!(
                cpu_used < Duration::from_millis(100),
                "reloading over a 200k-line HostsTable burned {cpu_used:?} executor CPU time (expected < 100ms)"
            );
            let cfg2 = prepare_lookup(&resolver, t0 + cooldown).await;
            assert_eq!(
                cfg2.hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("replaced.retire.local.").unwrap()),
                Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 99)), 0)][..])
            );

            let _ = prepare_lookup(&resolver, t0 + cooldown * 2).await;
            wait_bg_reload_done(&resolver).await;
            assert_eq!(
                old_weak.strong_count(),
                0,
                "retired 200k-line HostsTable must be reaped on the blocking thread during the next reload check"
            );
        });

        let _ = std::fs::remove_dir_all(&dir_for_cleanup);
    }

    /// Verifies that two executors cold-loading the exact same `/etc/hosts`
    /// file concurrently coalesce on `SHARED_HOSTS`'s blocking-thread `Condvar`
    /// so the file is parsed exactly once and both executors share one
    /// `Arc<HostsTable>`.
    #[cfg(not(miri))]
    #[test]
    fn concurrent_two_executors_cold_load_hosts_parses_once() {
        use std::io::Write;
        use std::sync::{atomic::Ordering, Barrier};

        let dir = std::env::temp_dir().join(format!(
            "glommio-dns-cold-coalesce-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolv_path = dir.join("resolv.conf");
        let hosts_path = dir.join("hosts");

        std::fs::write(&resolv_path, "nameserver 127.0.0.1\n").unwrap();
        {
            let file = std::fs::File::create(&hosts_path).unwrap();
            let mut writer = std::io::BufWriter::with_capacity(128 * 1024, file);
            for i in 0..80_000u32 {
                writeln!(
                    writer,
                    "10.{}.{}.{} cold-{i}.shared.local",
                    (i >> 16) & 0xff,
                    (i >> 8) & 0xff,
                    i & 0xff
                )
                .unwrap();
            }
            writer.flush().unwrap();
        }

        let parse_counter = hosts_parse_counter_for(&hosts_path);
        let parses_before = parse_counter.load(Ordering::Relaxed);
        let barrier = Arc::new(Barrier::new(2));

        let spawn_loader = |barrier: Arc<Barrier>, resolv_path: PathBuf, hosts_path: PathBuf| {
            crate::LocalExecutorBuilder::default()
                .spawn(move || async move {
                    let resolver =
                        Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                            DnsConfig::system(),
                            resolv_path,
                            hosts_path,
                            Duration::from_secs(60),
                        )));
                    barrier.wait();
                    let cfg = prepare_lookup(&resolver, Instant::now()).await;
                    Arc::clone(cfg.hosts.as_ref().unwrap())
                })
                .unwrap()
        };

        let h1 = spawn_loader(
            Arc::clone(&barrier),
            resolv_path.clone(),
            hosts_path.clone(),
        );
        let h2 = spawn_loader(barrier, resolv_path, hosts_path);

        let t1 = h1.join().unwrap();
        let t2 = h2.join().unwrap();

        let parses = parse_counter.load(Ordering::Relaxed) - parses_before;
        assert_eq!(
            parses, 1,
            "two executors concurrently cold-loading the same hosts file must parse it exactly once"
        );
        assert!(
            Arc::ptr_eq(&t1, &t2),
            "both executors must receive the exact same Arc<HostsTable>"
        );
        assert_eq!(
            t1.lookup(&Name::from_ascii("cold-79999.shared.local.").unwrap()),
            Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(10, 1, 56, 127)), 0)][..])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
