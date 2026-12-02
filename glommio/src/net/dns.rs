//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Native asynchronous DNS stub resolver built on `hickory-proto` wire
//! encoding/decoding and Glommio's shard-local `io_uring` [`UdpSocket`],
//! [`TcpStream`], and [`Timer`] primitives.
//!
//! IP literals, typed socket addresses, and scoped IPv6 literals resolve
//! synchronously without touching the network or allocating on the heap.
//! Hostname lookups execute completely asynchronously on the calling
//! [`LocalExecutor`](crate::LocalExecutor) with zero OS threads and a bounded
//! per-executor TTL cache.

use crate::{
    io::BufferedFile,
    net::{TcpConnector, UdpSocket},
    sys::Statx,
    timer::Timer,
    GlommioError, Result,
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
    cell::RefCell,
    collections::{hash_map::RandomState, HashMap},
    fmt,
    future::Future,
    hash::{BuildHasher, Hasher},
    io,
    iter::FusedIterator,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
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

/// Minimum interval between `statx(2)` checks on `/etc/resolv.conf` and
/// `/etc/hosts` for live reload detection.
const SYSTEM_RELOAD_COOLDOWN: Duration = Duration::from_secs(5);

/// Defensive upper bound on bytes read from `/etc/resolv.conf` or `/etc/hosts`
/// during asynchronous reload so oversized or virtual files cannot exhaust memory.
const MAX_SYSTEM_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Chunk size used for asynchronous `BufferedFile::read_at` loops when reading
/// `/etc/resolv.conf` and `/etc/hosts`.
const SYSTEM_FILE_READ_CHUNK: usize = 16 * 1024;

/// Number of rejected UDP packets received before unconditionally yielding
/// cooperatively to sibling tasks on the same executor shard.
const UDP_REJECT_YIELD_INTERVAL: usize = 16;

/// Default Unix path to the resolver configuration file.
const SYSTEM_RESOLV_CONF_PATH: &str = "/etc/resolv.conf";

/// Default Unix path to the static hosts file.
const SYSTEM_HOSTS_PATH: &str = "/etc/hosts";

/// Fallback nameserver when `/etc/resolv.conf` is absent or lists none.
const FALLBACK_NAMESERVER: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53));

#[derive(Debug, Clone, PartialEq, Eq)]
enum DnsConfigSource {
    System,
    Custom(Vec<SocketAddr>),
}

/// Configuration for a [`LocalExecutor`](crate::LocalExecutor)'s native
/// asynchronous DNS resolver.
///
/// By default ([`DnsConfig::system`]), each executor lazily reads
/// `/etc/resolv.conf` and `/etc/hosts` on its first non-literal hostname lookup,
/// so executors that never resolve hostnames perform zero startup I/O. Use
/// [`DnsConfig::custom`] to point an executor at explicit upstream nameserver
/// socket addresses (including non-standard ports) without reading
/// `/etc/resolv.conf`.
///
/// Pass a `DnsConfig` to
/// [`LocalExecutorBuilder::dns_config`](crate::LocalExecutorBuilder::dns_config)
/// or
/// [`LocalExecutorPoolBuilder::dns_config`](crate::LocalExecutorPoolBuilder::dns_config).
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
    /// `/etc/hosts` on the executor's first hostname lookup and automatically
    /// reloads them (flushing the shard cache) when either file changes.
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
    /// [`with_use_hosts_file(false)`](Self::with_use_hosts_file) to disable it.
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
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the number of full nameserver-list attempts before failing a query.
    ///
    /// Values below `1` are clamped to `1`. Overrides the `attempts` option
    /// from `/etc/resolv.conf` when using [`DnsConfig::system`].
    #[must_use]
    pub fn with_attempts(mut self, attempts: usize) -> Self {
        self.attempts = Some(attempts);
        self
    }

    /// Sets the search domain list appended to relative hostnames.
    ///
    /// Overrides `search` / `domain` directives from `/etc/resolv.conf` when
    /// using [`DnsConfig::system`].
    #[must_use]
    pub fn with_search_domains<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.search_domains = Some(domains.into_iter().map(Into::into).collect());
        self
    }

    /// Sets the minimum number of dots a relative hostname must contain before
    /// an initial absolute query is tried ahead of [`with_search_domains`](Self::with_search_domains).
    ///
    /// Overrides `options ndots` from `/etc/resolv.conf` when using
    /// [`DnsConfig::system`].
    #[must_use]
    pub fn with_ndots(mut self, ndots: u8) -> Self {
        self.ndots = Some(ndots);
        self
    }

    /// Controls whether `/etc/hosts` is consulted before issuing network DNS
    /// queries.
    #[must_use]
    pub fn with_use_hosts_file(mut self, enabled: bool) -> Self {
        self.use_hosts_file = enabled;
        self
    }

    /// Sets the maximum number of `(name, record_type)` entries retained in the
    /// shard-local TTL cache.
    ///
    /// Passing `0` disables caching completely.
    #[must_use]
    pub fn with_cache_capacity(mut self, capacity: usize) -> Self {
        self.cache_capacity = capacity;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    dev_major: u32,
    dev_minor: u32,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
}

impl FileFingerprint {
    fn from_statx(st: &Statx) -> Self {
        Self {
            dev_major: st.stx_dev_major,
            dev_minor: st.stx_dev_minor,
            ino: st.stx_ino,
            len: st.stx_size,
            mtime_sec: st.stx_mtime.tv_sec,
            mtime_nsec: st.stx_mtime.tv_nsec,
            ctime_sec: st.stx_ctime.tv_sec,
            ctime_nsec: st.stx_ctime.tv_nsec,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileLoadState {
    Unloaded,
    Absent,
    Loaded(FileFingerprint),
}

enum SystemFileRead {
    NotNeeded,
    Unchanged,
    Missing,
    Loaded { fp: FileFingerprint, data: Vec<u8> },
    TransientError,
}

fn glommio_err_kind(err: &GlommioError<()>) -> Option<io::ErrorKind> {
    match err {
        GlommioError::IoError(io_err) | GlommioError::EnhancedIoError { source: io_err, .. } => {
            Some(io_err.kind())
        }
        _ => None,
    }
}

/// Asynchronously opens, `statx`s, and (if changed) reads up to
/// [`MAX_SYSTEM_FILE_BYTES`] from `path` via Glommio's `io_uring`
/// [`BufferedFile`], distinguishing `ENOENT` ([`SystemFileRead::Missing`])
/// from transient I/O errors ([`SystemFileRead::TransientError`]).
async fn read_system_file_async(path: &Path, prev_fp: Option<&FileFingerprint>) -> SystemFileRead {
    let file = match BufferedFile::open(path).await {
        Ok(file) => file,
        Err(err) if glommio_err_kind(&err) == Some(io::ErrorKind::NotFound) => {
            return SystemFileRead::Missing;
        }
        Err(_) => return SystemFileRead::TransientError,
    };

    let st = match file.statx().await {
        Ok(st) => st,
        Err(_) => {
            let _ = file.close().await;
            return SystemFileRead::TransientError;
        }
    };
    let fp = FileFingerprint::from_statx(&st);
    if prev_fp == Some(&fp) {
        let _ = file.close().await;
        return SystemFileRead::Unchanged;
    }

    let initial_cap = usize::try_from(st.stx_size)
        .unwrap_or(SYSTEM_FILE_READ_CHUNK)
        .min(MAX_SYSTEM_FILE_BYTES)
        .min(64 * 1024);
    let mut data = Vec::with_capacity(initial_cap);
    let mut offset = 0u64;
    loop {
        let remaining = MAX_SYSTEM_FILE_BYTES.saturating_sub(data.len());
        if remaining == 0 {
            break;
        }
        let to_read = remaining.min(SYSTEM_FILE_READ_CHUNK);
        match file.read_at(offset, to_read).await {
            Ok(chunk) if chunk.is_empty() => break,
            Ok(chunk) => {
                data.extend_from_slice(&chunk);
                offset = offset.saturating_add(chunk.len() as u64);
            }
            Err(err) if glommio_err_kind(&err) == Some(io::ErrorKind::Interrupted) => continue,
            Err(_) => {
                let _ = file.close().await;
                return SystemFileRead::TransientError;
            }
        }
    }
    let _ = file.close().await;
    SystemFileRead::Loaded { fp, data }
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

#[derive(Debug, Clone, Default)]
struct HostsTable {
    entries: HashMap<Name, Vec<HostIp>>,
}

impl HostsTable {
    fn fallback_localhost() -> Self {
        let mut table = Self::default();
        if let Ok(mut name) = Name::from_ascii("localhost.") {
            name.set_fqdn(true);
            table.entries.insert(
                name.to_lowercase(),
                vec![
                    HostIp::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    HostIp::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                ],
            );
        }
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
                let Ok(mut name) = Name::from_str_relaxed(host_tok) else {
                    continue;
                };
                name.set_fqdn(true);
                let key = name.to_lowercase();
                let list = table.entries.entry(key).or_default();
                if !list.contains(&host_ip) {
                    list.push(host_ip);
                }
            }
        }
        table
    }

    fn lookup(&self, fqdn: &Name) -> Option<&[HostIp]> {
        let mut normalized = fqdn.clone();
        normalized.set_fqdn(true);
        self.entries
            .get(&normalized.to_lowercase())
            .map(Vec::as_slice)
    }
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
            if let Some(addr_tok) = tokens.next() {
                if tokens.next().is_none() {
                    if let Some(sa) = parse_nameserver_addr(addr_tok, &mut scope_resolver) {
                        nameservers.push(sa);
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
    let ndots = cfg.ndots.min(u32::from(u8::MAX)) as u8;
    let timeout = Duration::from_secs(u64::from(cfg.timeout.max(1)));
    let attempts = (cfg.attempts as usize).max(1);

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

#[derive(Debug, Clone)]
struct CacheEntry {
    outcome: CachedOutcome,
    expires_at: Instant,
    cname_hops: u8,
    last_used: u64,
}

#[derive(Debug)]
struct DnsCache {
    capacity: usize,
    clock: u64,
    entries: HashMap<CacheKey, CacheEntry>,
}

impl DnsCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<(CachedOutcome, Instant, u8)> {
        if self.capacity == 0 {
            return None;
        }
        let expired = match self.entries.get(key) {
            Some(entry) => now >= entry.expires_at,
            None => return None,
        };
        if expired {
            self.entries.remove(key);
            return None;
        }
        let tick = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some((entry.outcome.clone(), entry.expires_at, entry.cname_hops))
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
        let tick = self.next_tick();
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.outcome = outcome;
            existing.expires_at = expires_at;
            existing.cname_hops = cname_hops;
            existing.last_used = tick;
            return;
        }
        if self.entries.len() >= self.capacity {
            self.entries.retain(|_, entry| now < entry.expires_at);
        }
        if self.entries.len() >= self.capacity {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&evict_key);
            }
        }
        self.entries.insert(
            key,
            CacheEntry {
                outcome,
                expires_at,
                cname_hops,
                last_used: tick,
            },
        );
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
        self.entries.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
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
    hosts: Option<Rc<HostsTable>>,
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
    Loaded(FileFingerprint, Rc<HostsTable>),
    TransientError,
}

/// Shard-local DNS resolver owned by an executor's
/// [`ExecutorContext`](crate::executor::ExecutorContext).
///
/// All borrows through `RefCell<ShardDnsResolver>` are strictly synchronous and
/// released before any `.await` point so concurrent hostname lookups on the
/// same shard never conflict.
#[derive(Debug)]
pub(crate) struct ShardDnsResolver {
    config: DnsConfig,
    resolv_state: FileLoadState,
    hosts_state: FileLoadState,
    resolv: Option<ParsedResolvConf>,
    hosts: Option<Rc<HostsTable>>,
    effective: Option<Rc<EffectiveConfig>>,
    last_system_check: Option<Instant>,
    reload_cooldown: Duration,
    cache: DnsCache,
    config_epoch: u64,
    rng_state: u64,
    resolv_path: PathBuf,
    hosts_path: PathBuf,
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
            resolv_path: PathBuf::from(SYSTEM_RESOLV_CONF_PATH),
            hosts_path: PathBuf::from(SYSTEM_HOSTS_PATH),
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
            resolv_path,
            hosts_path,
        }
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
        let ndots = self.config.ndots.unwrap_or(base_ndots);
        let timeout = self.config.timeout.unwrap_or(base_timeout);
        let attempts = self.config.attempts.unwrap_or(base_attempts).max(1);
        let hosts = if self.config.use_hosts_file {
            Some(
                self.hosts
                    .as_ref()
                    .map(Rc::clone)
                    .unwrap_or_else(|| Rc::new(HostsTable::fallback_localhost())),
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
            resolv_path: self.resolv_path.clone(),
            hosts_path: self.hosts_path.clone(),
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
        let mut had_transient_error = false;
        let mut state_changed = false;

        match resolv_reload {
            ParsedResolvReload::NotNeeded | ParsedResolvReload::Unchanged => {}
            ParsedResolvReload::TransientError => {
                had_transient_error = true;
            }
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
            ParsedHostsReload::NotNeeded | ParsedHostsReload::Unchanged => {}
            ParsedHostsReload::TransientError => {
                had_transient_error = true;
            }
            ParsedHostsReload::Missing => {
                if self.hosts_state != FileLoadState::Absent {
                    self.hosts = Some(Rc::new(HostsTable::fallback_localhost()));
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

        if !had_transient_error {
            self.last_system_check = Some(self.last_system_check.map_or(now, |prev| prev.max(now)));
        }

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
    let plan = match resolver.borrow_mut().plan_system_reload(now) {
        ReloadDecision::Cached(eff) => return eff,
        ReloadDecision::Reload(plan) => plan,
    };

    let (resolv_raw, hosts_raw) = zip(
        async {
            if plan.needs_resolv {
                read_system_file_async(&plan.resolv_path, plan.prev_resolv_fp.as_ref()).await
            } else {
                SystemFileRead::NotNeeded
            }
        },
        async {
            if plan.needs_hosts {
                read_system_file_async(&plan.hosts_path, plan.prev_hosts_fp.as_ref()).await
            } else {
                SystemFileRead::NotNeeded
            }
        },
    )
    .await;

    let resolv_reload = match resolv_raw {
        SystemFileRead::NotNeeded => ParsedResolvReload::NotNeeded,
        SystemFileRead::Unchanged => ParsedResolvReload::Unchanged,
        SystemFileRead::Missing => ParsedResolvReload::Missing,
        SystemFileRead::Loaded { fp, data } => {
            ParsedResolvReload::Loaded(fp, parse_resolv_conf_bytes(&data))
        }
        SystemFileRead::TransientError => ParsedResolvReload::TransientError,
    };
    let hosts_reload = match hosts_raw {
        SystemFileRead::NotNeeded => ParsedHostsReload::NotNeeded,
        SystemFileRead::Unchanged => ParsedHostsReload::Unchanged,
        SystemFileRead::Missing => ParsedHostsReload::Missing,
        SystemFileRead::Loaded { fp, data } => ParsedHostsReload::Loaded(
            fp,
            Rc::new(HostsTable::parse(&String::from_utf8_lossy(&data))),
        ),
        SystemFileRead::TransientError => ParsedHostsReload::TransientError,
    };

    resolver
        .borrow_mut()
        .apply_system_reload(now, resolv_reload, hosts_reload)
}

/// Generates an unpredictable 16-bit DNS transaction ID.
///
/// Uses `libc::getrandom(2)` on Linux targets outside Miri, falling back to a
/// SplitMix64 stream seeded from [`RandomState`] under Miri or if `getrandom`
/// fails.
///
/// # Safety
///
/// Passes a valid writable 2-byte stack buffer `&mut buf` with its exact length
/// `2` and flags `0` to `libc::getrandom`.
fn generate_txid(rng_state: &mut u64) -> u16 {
    #[cfg(not(miri))]
    {
        let mut buf = [0u8; 2];
        loop {
            let ret = unsafe { libc::getrandom(buf.as_mut_ptr().cast::<libc::c_void>(), 2, 0) };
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

fn timed_out_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ETIMEDOUT)
}

fn glommio_err_to_io(err: GlommioError<()>) -> io::Error {
    match err {
        GlommioError::IoError(io_err) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

/// Polls `fut` until completion or until `deadline` expires, returning
/// `ETIMEDOUT` on expiry without allocating a timer if `fut` finishes eagerly.
async fn with_deadline<F, T>(deadline: Instant, fut: F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut fut = std::pin::pin!(fut);
    let mut timer: Option<Timer> = None;
    poll_fn(|cx| {
        if Instant::now() >= deadline {
            return Poll::Ready(Err(timed_out_error()));
        }
        if let Poll::Ready(res) = fut.as_mut().poll(cx) {
            return Poll::Ready(res);
        }
        let timer = match timer.as_mut() {
            Some(timer) => timer,
            None => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Poll::Ready(Err(timed_out_error()));
                };
                if rem.is_zero() {
                    return Poll::Ready(Err(timed_out_error()));
                }
                timer.insert(Timer::new(rem))
            }
        };
        if Pin::new(timer).poll(cx).is_ready() {
            return Poll::Ready(Err(timed_out_error()));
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

fn peer_matches(peer: SocketAddr, nameserver: SocketAddr) -> bool {
    if peer == nameserver {
        return true;
    }
    if nameserver.ip().is_unspecified() && peer.port() == nameserver.port() {
        return match (peer, nameserver) {
            (SocketAddr::V4(p), SocketAddr::V4(_)) => p.ip().is_loopback(),
            (SocketAddr::V6(p), SocketAddr::V6(_)) => p.ip().is_loopback(),
            _ => false,
        };
    }
    false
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

/// Extracts `A` or `AAAA` records matching `start_name` from `msg.answers`,
/// walking any in-packet CNAME chain up to `MAX_CNAME_HOPS` while ignoring
/// unsolicited records whose owner name does not match the chain.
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
                if !ips.contains(&ip) {
                    ips.push(ip);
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

/// Expands `host` into ordered FQDN search candidates honoring `ndots` and
/// `search` domains, deduplicated while preserving search priority.
fn build_search_candidates(
    host: &str,
    search: &[Name],
    ndots: u8,
) -> io::Result<(Name, Vec<Name>)> {
    if host.is_empty() || host == "." || host.bytes().any(|b| b.is_ascii_whitespace() || b == 0) {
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

fn bind_ephemeral_udp(nameserver: SocketAddr) -> io::Result<UdpSocket> {
    let (domain, bind_addr) = match nameserver {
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
    Ok(UdpSocket::from(sock))
}

async fn exchange_udp_once(
    nameserver: SocketAddr,
    wire_query: &[u8],
    txid: u16,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
) -> io::Result<Message> {
    let socket = bind_ephemeral_udp(nameserver)?;
    with_deadline(deadline, async {
        socket
            .send_to(wire_query, nameserver)
            .await
            .map_err(glommio_err_to_io)
    })
    .await?;

    let mut buf = vec![0u8; UDP_RECV_BUF_SIZE];
    let mut rejected = 0usize;
    loop {
        if Instant::now() >= deadline {
            return Err(timed_out_error());
        }
        let (n, peer) = with_deadline(deadline, async {
            socket.recv_from(&mut buf).await.map_err(glommio_err_to_io)
        })
        .await?;

        if peer_matches(peer, nameserver) {
            if let Some(msg) = validate_response(&buf[..n], txid, qname, qtype) {
                return Ok(msg);
            }
        }

        rejected = rejected.saturating_add(1);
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
        return Err(timed_out_error());
    };
    if remaining.is_zero() {
        return Err(timed_out_error());
    }
    let query_len = u16::try_from(wire_query.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "DNS query exceeds 65535 bytes")
    })?;

    let mut stream = TcpConnector::new()
        .nodelay(true)
        .timeout(Some(remaining))
        .connect(nameserver)
        .await
        .map_err(glommio_err_to_io)?;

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

async fn exchange_tcp_with_edns_fallback(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    nameserver: SocketAddr,
    qname: &Name,
    qtype: RecordType,
    deadline: Instant,
) -> io::Result<Message> {
    let txid = resolver.borrow_mut().next_txid();
    let wire_edns = build_query_wire(txid, qname, qtype, true)?;
    let msg = exchange_tcp_once(nameserver, &wire_edns, txid, qname, qtype, deadline).await?;
    if is_edns_rejected(msg.metadata.response_code) {
        let plain_txid = resolver.borrow_mut().next_txid();
        let wire_plain = build_query_wire(plain_txid, qname, qtype, false)?;
        return exchange_tcp_once(nameserver, &wire_plain, plain_txid, qname, qtype, deadline)
            .await;
    }
    Ok(msg)
}

async fn exchange_nameserver(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    nameserver: SocketAddr,
    qname: &Name,
    qtype: RecordType,
    timeout: Duration,
    use_vc: bool,
) -> io::Result<Message> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + DEFAULT_DNS_TIMEOUT);

    if use_vc {
        let msg =
            exchange_tcp_with_edns_fallback(resolver, nameserver, qname, qtype, deadline).await?;
        return check_definitive_rcode(nameserver, msg);
    }

    let txid = resolver.borrow_mut().next_txid();
    let wire_edns = build_query_wire(txid, qname, qtype, true)?;
    let mut msg = exchange_udp_once(nameserver, &wire_edns, txid, qname, qtype, deadline).await?;

    if is_edns_rejected(msg.metadata.response_code) {
        let plain_txid = resolver.borrow_mut().next_txid();
        let wire_plain = build_query_wire(plain_txid, qname, qtype, false)?;
        msg =
            exchange_udp_once(nameserver, &wire_plain, plain_txid, qname, qtype, deadline).await?;
        if msg.metadata.truncation {
            let tcp_txid = resolver.borrow_mut().next_txid();
            let tcp_wire = build_query_wire(tcp_txid, qname, qtype, false)?;
            msg =
                exchange_tcp_once(nameserver, &tcp_wire, tcp_txid, qname, qtype, deadline).await?;
        }
        return check_definitive_rcode(nameserver, msg);
    }

    if msg.metadata.truncation {
        msg = exchange_tcp_with_edns_fallback(resolver, nameserver, qname, qtype, deadline).await?;
    }

    check_definitive_rcode(nameserver, msg)
}

fn check_definitive_rcode(nameserver: SocketAddr, msg: Message) -> io::Result<Message> {
    match msg.metadata.response_code {
        ResponseCode::NoError | ResponseCode::NXDomain => Ok(msg),
        rcode => Err(io::Error::other(format!(
            "DNS server {nameserver} returned {rcode}"
        ))),
    }
}

async fn exchange_across_nameservers(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    cfg: &EffectiveConfig,
    qname: &Name,
    qtype: RecordType,
) -> io::Result<Message> {
    if cfg.nameservers.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no DNS nameservers configured",
        ));
    }
    let mut last_err = None;
    for _ in 0..cfg.attempts {
        for &ns in &cfg.nameservers {
            match exchange_nameserver(resolver, ns, qname, qtype, cfg.timeout, cfg.use_vc).await {
                Ok(msg) => return Ok(msg),
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("DNS resolution failed")))
}

async fn resolve_record_type(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    cfg: &EffectiveConfig,
    qname: &Name,
    qtype: RecordType,
) -> io::Result<CachedOutcome> {
    let initial_key = CacheKey::new(qname, qtype);
    let initial_cached = resolver
        .borrow_mut()
        .cache_get(cfg.epoch, &initial_key, Instant::now());
    if let Some((cached, _, _)) = initial_cached {
        return Ok(cached);
    }

    let mut current_name = initial_key.name.clone();
    let mut visited = Vec::with_capacity(4);
    let mut hops = 0usize;
    let mut chain_deadline: Option<Instant> = None;

    loop {
        if current_name != initial_key.name {
            let hop_key = CacheKey::new(&current_name, qtype);
            let now = Instant::now();
            let cached_hop = resolver.borrow_mut().cache_get(cfg.epoch, &hop_key, now);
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
                    resolver.borrow_mut().cache_insert_until(
                        cfg.epoch,
                        initial_key,
                        cached.clone(),
                        final_deadline,
                        total_hops as u8,
                        now,
                    );
                }
                return Ok(cached);
            }
        }

        let msg = exchange_across_nameservers(resolver, cfg, &current_name, qtype).await?;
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
                    if let Some(expires_at) = chain_deadline {
                        resolver.borrow_mut().cache_insert_until(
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
                            if let Some(expires_at) = chain_deadline {
                                resolver.borrow_mut().cache_insert_until(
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
                                if let Some(expires_at) = chain_deadline {
                                    resolver.borrow_mut().cache_insert_until(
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
                            if let Some(expires_at) = chain_deadline {
                                resolver.borrow_mut().cache_insert_until(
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

enum CandidateOutcome {
    Found(Vec<IpAddr>),
    NotFound,
    Error(io::Error),
}

async fn resolve_candidate(
    resolver: &Rc<RefCell<ShardDnsResolver>>,
    cfg: &EffectiveConfig,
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
        Ok(CachedOutcome::Records(v6s)) => {
            for ip in v6s {
                if !ips.contains(&ip) {
                    ips.push(ip);
                }
            }
        }
        Ok(CachedOutcome::NoData | CachedOutcome::NxDomain) => {}
        Err(err) => {
            first_err = Some(err);
        }
    }

    match res_a {
        Ok(CachedOutcome::Records(v4s)) => {
            for ip in v4s {
                if !ips.contains(&ip) {
                    ips.push(ip);
                }
            }
        }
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

async fn resolve_hostname_async(host: String, port: u16) -> io::Result<ResolvedAddrs> {
    let plan = prepare_hostname_connect(host, port).await?;
    let HostnameConnectPlan::Network {
        resolver,
        cfg,
        root_name,
        candidates,
        host,
        port,
    } = plan
    else {
        let HostnameConnectPlan::Immediate(addrs) = plan else {
            unreachable!();
        };
        return Ok(addrs);
    };

    for candidate in &candidates {
        if candidate != &root_name {
            if let Some(addrs) = cfg.lookup_hosts(candidate, port) {
                return Ok(addrs);
            }
        }

        match resolve_candidate(&resolver, &cfg, candidate).await {
            CandidateOutcome::Found(ips) => {
                let addrs: Vec<SocketAddr> = ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                return Ok(ResolvedAddrs::from_vec(addrs));
            }
            CandidateOutcome::NotFound => continue,
            CandidateOutcome::Error(err) => return Err(err),
        }
    }

    Err(io::Error::other(format!(
        "failed to lookup address information for {host}"
    )))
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

    /// Synchronously resolves `(host, port)` when `host` is an IPv4, IPv6, or
    /// scoped IPv6 literal, rejects empty strings or interior NUL bytes
    /// immediately, and otherwise runs native asynchronous DNS resolution on
    /// the active executor.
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
    }
}

/// Converts or resolves a value asynchronously into one or more [`SocketAddr`]
/// values without blocking the executor thread.
///
/// This is the asynchronous counterpart to [`std::net::ToSocketAddrs`].
/// Concrete socket addresses, `(IpAddr, u16)` tuples, small address slices
/// (`<= 4` entries inline; slices with `> 4` entries allocate a `Vec`), and
/// string IPv4/IPv6/scoped-IPv6 literals (such as `"127.0.0.1:8080"`,
/// `"[::1]:8080"`, or `"[fe80::1%lo]:8080"`) resolve synchronously without
/// performing network I/O. Hostnames (such as `"example.com:443"` or
/// `("localhost", 8080)`) are resolved natively on the calling
/// [`LocalExecutor`](crate::LocalExecutor)'s `io_uring` reactor with zero
/// background OS threads and a shard-local TTL cache configured via
/// [`DnsConfig`].
///
/// This trait is sealed and cannot be implemented outside `glommio`.
pub trait ToSocketAddrs: sealed::Sealed {}

impl<T: ToSocketAddrs + ?Sized> ToSocketAddrs for &T {}

impl<T: sealed::Sealed + ?Sized> sealed::Sealed for &T {
    fn resolve(&self) -> ResolveFuture {
        (**self).resolve()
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
/// IP literals, typed socket addresses, and scoped IPv6 literals resolve
/// immediately without network I/O. Hostname lookups run natively on the
/// calling [`LocalExecutor`](crate::LocalExecutor)'s `io_uring` reactor using
/// its configured [`DnsConfig`] (defaulting to `/etc/resolv.conf` and
/// `/etc/hosts`) with zero OS threads.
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

    /// Verifies `DnsConfig` builder ergonomics, equality, and defaults.
    #[test]
    fn dns_config_builders_and_defaults() {
        let sys = DnsConfig::system();
        assert_eq!(sys, DnsConfig::default());
        let ns: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let custom = DnsConfig::custom([ns])
            .with_timeout(Duration::from_millis(250))
            .with_attempts(3)
            .with_search_domains(["svc.local"])
            .with_ndots(2)
            .with_use_hosts_file(false)
            .with_cache_capacity(64);
        assert_eq!(custom, custom.clone());
        assert_ne!(custom, sys);
    }

    /// Verifies asynchronous `BufferedFile`-backed `/etc/resolv.conf` and
    /// `/etc/hosts` loading, cooldown throttling, `Rc<EffectiveConfig>` reuse,
    /// transient I/O error preservation without advancing cooldown, `ENOENT`
    /// fallback, epoch-guarded cache reads/writes, and zero file I/O for
    /// custom configs with hosts disabled.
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

            let cfg2 = prepare_lookup(&resolver, t0 + cooldown).await;
            assert!(!Rc::ptr_eq(&cfg1, &cfg2));
            assert_eq!(cfg2.nameservers, vec!["192.0.2.2:53".parse().unwrap()]);
            assert_eq!(cfg2.ndots, 3);
            assert_eq!(
                resolver.borrow().cache.len(),
                0,
                "cache must flush when resolv.conf changes after cooldown"
            );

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
                Some(t0 + cooldown * 2),
                "transient error must not advance reload cooldown"
            );

            std::fs::remove_dir(&resolv_path).unwrap();
            std::fs::write(&resolv_path, "nameserver 192.0.2.3\n").unwrap();
            let cfg_recovered =
                prepare_lookup(&resolver, t0 + cooldown * 3 + Duration::from_millis(10)).await;
            assert_eq!(
                cfg_recovered.nameservers,
                vec!["192.0.2.3:53".parse().unwrap()],
                "recovery immediately after transient error must retry without waiting cooldown"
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

            let cfg_still_absent = prepare_lookup(&resolver, t0 + cooldown * 6).await;
            assert!(
                Rc::ptr_eq(&cfg_absent, &cfg_still_absent),
                "unchanged ENOENT state must keep the same EffectiveConfig"
            );

            std::fs::write(&hosts_path, "127.0.0.2 host-b.local\n").unwrap();
            let cfg_hosts_new = prepare_lookup(&resolver, t0 + cooldown * 7).await;
            assert_eq!(
                cfg_hosts_new
                    .hosts
                    .as_ref()
                    .unwrap()
                    .lookup(&Name::from_ascii("host-b.local.").unwrap()),
                Some(&[HostIp::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 0)][..])
            );

            let opens_during_system = crate::executor().io_stats().all_rings().files_opened();
            assert!(
                opens_during_system > 0,
                "system reload checks must use asynchronous BufferedFile io_uring opens"
            );
            let custom = Rc::new(RefCell::new(ShardDnsResolver::with_paths_and_cooldown(
                DnsConfig::custom(["127.0.0.1:5353".parse().unwrap()])
                    .with_search_domains(["svc.local"])
                    .with_use_hosts_file(false),
                dir.join("missing-resolv"),
                dir.join("missing-hosts"),
                Duration::ZERO,
            )));
            let c1 = prepare_lookup(&custom, t0).await;
            let c2 = prepare_lookup(&custom, t0 + Duration::from_secs(60)).await;
            let opens_during_custom = crate::executor().io_stats().all_rings().files_opened();
            assert_eq!(
                opens_during_custom, 0,
                "custom config with hosts disabled must perform zero file I/O"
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
            .with_timeout(Duration::from_millis(80))
            .with_attempts(2)
            .with_search_domains(["corp.test"])
            .with_ndots(1)
            .with_use_hosts_file(false)
            .with_cache_capacity(128);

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

            let spoofed: Vec<SocketAddr> =
                lookup_host(("spoof.test", 443)).await.unwrap().collect();
            assert_eq!(spoofed, vec![SocketAddr::from(([127, 0, 0, 2], 443))]);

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
            .with_timeout(Duration::from_millis(250))
            .with_attempts(1)
            .with_use_hosts_file(false)
            .with_cache_capacity(128);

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
            .with_timeout(Duration::from_secs(2))
            .with_attempts(1)
            .with_use_hosts_file(false)
            .with_cache_capacity(128);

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
}
