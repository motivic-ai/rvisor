//! Multi-core flow-hash-sharded TCP engine (`TcpEngine`) with lock-order-safe
//! dual-stack listener registry, stateless SYN cookies, T8 snapshot/restore,
//! clone reset (Hazard B:F5.4), and M8 chained schema upgrades.
//!
//! # Lock Ordering Guarantee
//! - Data-plane packets on established flows acquire **only** their single flow-hash
//!   `TcpShard` mutex — **zero global dataplane lock**.
//! - `TcpEngine` NEVER nests a `TcpShard` mutex with the `ListenerRegistry` / `UnboundTable`
//!   lock. All transitions across listener <-> shard drop the first lock before acquiring
//!   the second, making AB-BA listener/child and TIME_WAIT deadlocks structurally impossible.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_INET, AF_INET6, DeferredActions, IPPROTO_TCP, PeerCredentials, Readiness, SOCK_STREAM,
    SandboxEpoch, SnapshotError, WaitToken, net_errno,
};
use crate::sockopt::{self, SocketOptions, SocketTimeout, SockoptTarget, TcpInfo};
use crate::tcp::columns::{
    BufMetaRow, CongestionAlgo, ConnHandle, ConnTupleRow, NetSchemaVersion, OPT_FLAG_BOUND,
    OPT_FLAG_CORK, OPT_FLAG_KEEPALIVE, OPT_FLAG_LINGER_ON, OPT_FLAG_NODELAY, OPT_FLAG_QUICKACK,
    OPT_FLAG_RCVBUF_LOCK, OPT_FLAG_REUSEADDR, OPT_FLAG_REUSEPORT, OPT_FLAG_SNDBUF_LOCK,
    OPT_FLAG_SYN_COOKIES_FORCED, OPT_FLAG_V6ONLY, SackCubicRackRow, TcpHotRow, TcpOptsRow,
    TcpState,
};
use crate::tcp::flow_map::CacheAligned;
use crate::tcp::shard::{
    LossEvent, RecoveryStats, SegmentOutcome, ShardSnapshot, TcpConfig, TcpProcEntry, TcpShard,
    addrs_overlap,
};
use crate::tcp::syn_cookie::SynCookieSecret;
use crate::wire::ip::{IpAddrBytes, flow_hash_from_tuple};
use crate::wire::nic::{
    ChecksumMode, NIC_FLAG_EGRESS, NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};
use crate::wire::tcp::{
    ParsedTcpSegment, TCP_ACK, TCP_ECE, TCP_RST, TCP_SYN, TcpOptions, TcpTxParams, tcp_packet_len,
    write_ip_tcp_into,
};

/// Linux TCP socket option constants not in the 27-entry core `sockopt/` codegen table.
pub const TCP_SYNCNT: i32 = 7;
pub const TCP_LINGER2: i32 = 8;
pub const TCP_DEFER_ACCEPT: i32 = 9;
pub const TCP_QUICKACK: i32 = 12;
pub const TCP_CONGESTION: i32 = 13;

/// Default Linux `TCP_LINGER2` (`net.ipv4.tcp_fin_timeout`, 60 seconds).
const DEFAULT_TCP_LINGER2_SECS: i32 = 60;

#[inline]
fn write_trunc_i32(out: &mut [u8], value: i32) -> usize {
    let bytes = value.to_ne_bytes();
    let n = out.len().min(bytes.len());
    out[..n].copy_from_slice(&bytes[..n]);
    n
}

/// Returns true for `IPPROTO_TCP` integer socket options whose Linux `do_tcp_getsockopt`
/// truncates the 4-byte integer result to `min(optlen, sizeof(int))` instead of failing
/// with `EINVAL` on sub-4-byte buffers.
#[inline]
const fn is_tcp_int_sockopt(optname: i32) -> bool {
    matches!(optname, 1..=10 | 12 | 18 | 36)
}

/// Default number of cache-line-isolated flow-hash shards (power of two).
pub const DEFAULT_TCP_SHARDS: usize = 16;

/// Unified handle representing any TCP socket (unbound, listening, or sharded connection).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum TcpSocketId {
    /// Unbound, bound-not-connected, or listening socket tracked in the control table.
    Control(u32),
    /// Connected / connecting / passive-accepted connection living in its RSS flow-hash shard.
    Conn(ConnHandle),
}

impl TcpSocketId {
    /// Derive a globally unique [`WaitToken`] without acquiring any lock.
    #[inline]
    pub const fn wait_token(self) -> WaitToken {
        match self {
            Self::Control(id) => WaitToken((0x4Cu64 << 56) | (id as u64)),
            Self::Conn(h) => h.wait_token(),
        }
    }
}

/// Bind address specification for TCP/UDP sockets.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct SocketAddr {
    pub ip: IpAddrBytes,
    pub port: u16,
}

impl SocketAddr {
    pub const fn new(ip: IpAddrBytes, port: u16) -> Self {
        Self { ip, port }
    }

    pub const fn v4(a: u8, b: u8, c: u8, d: u8, port: u16) -> Self {
        Self {
            ip: IpAddrBytes::v4(a, b, c, d),
            port,
        }
    }

    pub const fn v6(bytes: [u8; 16], port: u16) -> Self {
        Self {
            ip: IpAddrBytes::v6(bytes),
            port,
        }
    }
}

/// State of a control-plane socket (newly created, bound, listening, or transitioned to a shard).
#[derive(Clone, Debug)]
pub struct ControlSocketState {
    pub id: u32,
    pub domain: u8,
    pub bound_ip: Option<IpAddrBytes>,
    pub bound_port: u16,
    pub listening: bool,
    /// Listener that takes SYNs for any destination address and port
    /// ([`TcpEngine::listen_any_destination`]); never set through the socket syscalls.
    pub any_destination: bool,
    pub shutdown_rd: bool,
    pub backlog: u32,
    pub syn_backlog: u32,
    pub accept_queue: VecDeque<ConnHandle>,
    pub syn_children: Vec<ConnHandle>,
    pub sockopts: SocketOptions,
    pub quickack: bool,
    pub linger2: i32,
    pub cc_algo: CongestionAlgo,
    pub defer_accept_secs: u32,
    pub syn_retries: u8,
    pub force_syn_cookies: bool,
    pub sandbox_epoch: u64,
    /// Once `connect()` succeeds in placing the socket into its flow-hash shard, redirects here.
    pub promoted: Option<ConnHandle>,
    /// VFS socket inode (`FileDescription` handle) exposed in `/proc/net/tcp{,6}` (`0` = unset).
    pub inode: u64,
}

impl ControlSocketState {
    fn to_tcp_opts_row(&self) -> TcpOptsRow {
        let mut opt_flags = 0u16;
        if self.sockopts.tcp_nodelay {
            opt_flags |= OPT_FLAG_NODELAY;
        }
        if self.sockopts.tcp_cork {
            opt_flags |= OPT_FLAG_CORK;
        }
        if self.quickack {
            opt_flags |= OPT_FLAG_QUICKACK;
        }
        if self.sockopts.keepalive {
            opt_flags |= OPT_FLAG_KEEPALIVE;
        }
        if self.sockopts.reuse_addr {
            opt_flags |= OPT_FLAG_REUSEADDR;
        }
        if self.sockopts.reuse_port {
            opt_flags |= OPT_FLAG_REUSEPORT;
        }
        if self.sockopts.linger.onoff {
            opt_flags |= OPT_FLAG_LINGER_ON;
        }
        if self.sockopts.ipv6_v6only {
            opt_flags |= OPT_FLAG_V6ONLY;
        }
        if self.bound_port != 0 {
            opt_flags |= OPT_FLAG_BOUND;
        }
        if self.force_syn_cookies {
            opt_flags |= OPT_FLAG_SYN_COOKIES_FORCED;
        }
        if self.sockopts.sndbuf_locked {
            opt_flags |= OPT_FLAG_SNDBUF_LOCK;
        }
        if self.sockopts.rcvbuf_locked {
            opt_flags |= OPT_FLAG_RCVBUF_LOCK;
        }
        TcpOptsRow {
            opt_flags,
            maxseg_override: if self.sockopts.tcp_maxseg != sockopt::DEFAULT_TCP_MAXSEG {
                self.sockopts.tcp_maxseg.clamp(88, 65535) as u16
            } else {
                0
            },
            linger_secs: self.sockopts.linger.linger_secs.clamp(0, 65535) as u16,
            keepidle_secs: self.sockopts.tcp_keepidle.clamp(1, 65535) as u16,
            keepintvl_secs: self.sockopts.tcp_keepintvl.clamp(1, 65535) as u16,
            keepcnt: self.sockopts.tcp_keepcnt.clamp(1, 127) as u8,
            keepalive_probes_sent: 0,
            syn_retries: self.syn_retries,
            max_retransmits: 15,
            persist_probes_sent: 0,
            unacked_data_segs: 0,
            user_timeout_ms: self.sockopts.tcp_user_timeout,
            defer_accept_secs: self.defer_accept_secs,
            rcv_auto_start_us: 0,
            rcv_auto_bytes: 0,
        }
    }
}

/// Cold socket options not stored in the hot `TcpOptsRow` column (e.g. `SO_RCVTIMEO`,
/// `SO_SNDTIMEO`, `SO_BROADCAST`, `SO_PASSCRED`, `SO_TIMESTAMP`, `SO_NO_CHECK`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct TcpConnExtraOpts {
    rcvtimeo: SocketTimeout,
    sndtimeo: SocketTimeout,
    rcvlowat: i32,
    broadcast: bool,
    passcred: bool,
    has_bpf_filter: bool,
    no_check: bool,
    timestamp: bool,
    tcp_syncnt: u8,
    tcp_linger2: i32,
    tcp_defer_accept: u32,
    tcp_window_clamp: u32,
    tcp_inq: bool,
    ip_tos: u8,
    ip_pktinfo: bool,
    ip_recvttl: bool,
    ip_recvtos: bool,
    ip_recvorigdstaddr: bool,
    ip_mtu_discover: i32,
    ipv6_tclass: u8,
    ipv6_recvtclass: bool,
    ipv6_recvhoplimit: bool,
    ipv6_recvpktinfo: bool,
    ipv6_recvorigdstaddr: bool,
}

impl Default for TcpConnExtraOpts {
    fn default() -> Self {
        Self::from_options(&SocketOptions::default())
    }
}

impl TcpConnExtraOpts {
    fn from_options(opts: &SocketOptions) -> Self {
        Self {
            rcvtimeo: opts.rcvtimeo,
            sndtimeo: opts.sndtimeo,
            rcvlowat: opts.rcvlowat,
            broadcast: opts.broadcast,
            passcred: opts.passcred,
            has_bpf_filter: opts.has_bpf_filter,
            no_check: opts.no_check,
            timestamp: opts.timestamp,
            tcp_syncnt: opts.tcp_syncnt,
            tcp_linger2: DEFAULT_TCP_LINGER2_SECS,
            tcp_defer_accept: opts.tcp_defer_accept,
            tcp_window_clamp: opts.tcp_window_clamp,
            tcp_inq: opts.tcp_inq,
            ip_tos: opts.ip_tos,
            ip_pktinfo: opts.ip_pktinfo,
            ip_recvttl: opts.ip_recvttl,
            ip_recvtos: opts.ip_recvtos,
            ip_recvorigdstaddr: opts.ip_recvorigdstaddr,
            ip_mtu_discover: opts.ip_mtu_discover,
            ipv6_tclass: opts.ipv6_tclass,
            ipv6_recvtclass: opts.ipv6_recvtclass,
            ipv6_recvhoplimit: opts.ipv6_recvhoplimit,
            ipv6_recvpktinfo: opts.ipv6_recvpktinfo,
            ipv6_recvorigdstaddr: opts.ipv6_recvorigdstaddr,
        }
    }

    fn apply_to(&self, opts: &mut SocketOptions) {
        opts.rcvtimeo = self.rcvtimeo;
        opts.sndtimeo = self.sndtimeo;
        opts.rcvlowat = self.rcvlowat;
        opts.broadcast = self.broadcast;
        opts.passcred = self.passcred;
        opts.has_bpf_filter = self.has_bpf_filter;
        opts.no_check = self.no_check;
        opts.timestamp = self.timestamp;
        opts.tcp_syncnt = self.tcp_syncnt;
        opts.tcp_defer_accept = self.tcp_defer_accept;
        opts.tcp_window_clamp = self.tcp_window_clamp;
        opts.tcp_inq = self.tcp_inq;
        opts.ip_tos = self.ip_tos;
        opts.ip_pktinfo = self.ip_pktinfo;
        opts.ip_recvttl = self.ip_recvttl;
        opts.ip_recvtos = self.ip_recvtos;
        opts.ip_recvorigdstaddr = self.ip_recvorigdstaddr;
        opts.ip_mtu_discover = self.ip_mtu_discover;
        opts.ipv6_tclass = self.ipv6_tclass;
        opts.ipv6_recvtclass = self.ipv6_recvtclass;
        opts.ipv6_recvhoplimit = self.ipv6_recvhoplimit;
        opts.ipv6_recvpktinfo = self.ipv6_recvpktinfo;
        opts.ipv6_recvorigdstaddr = self.ipv6_recvorigdstaddr;
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Control table for unbound sockets, listeners, and bound port tracking.
#[derive(Clone, Debug, Default)]
struct ControlTable {
    sockets: HashMap<u32, ControlSocketState>,
    next_id: u32,
    /// Ephemeral port allocation cursor inside `[port_range_min, port_range_max]`.
    ephemeral_cursor: u16,
    port_range: (u16, u16),
    /// Active local bound ports (including listeners and bound active sockets) to avoid collisions.
    bound_ports: HashMap<(u8, [u8; 16], u16), Vec<u32>>,
    /// Cold socket options for sharded TCP connections (`SO_RCVTIMEO`, `SO_SNDTIMEO`, etc.).
    conn_extra_opts: HashMap<ConnHandle, TcpConnExtraOpts>,
}

impl ControlTable {
    fn new(port_range: (u16, u16)) -> Self {
        Self {
            sockets: HashMap::new(),
            next_id: 1,
            ephemeral_cursor: port_range.0,
            port_range,
            bound_ports: HashMap::new(),
            conn_extra_opts: HashMap::new(),
        }
    }

    fn alloc_ephemeral_port(
        &mut self,
        ip: &IpAddrBytes,
        shard_ports: &[(IpAddrBytes, u16)],
    ) -> Result<u16, Errno> {
        let (lo, hi) = self.port_range;
        let span = (hi.saturating_sub(lo) as usize) + 1;
        for _ in 0..span {
            let candidate = self.ephemeral_cursor;
            self.ephemeral_cursor = if candidate >= hi { lo } else { candidate + 1 };
            let in_use = self.is_port_bound_any_addr(ip.version, ip, candidate, shard_ports);
            if !in_use {
                return Ok(candidate);
            }
        }
        Err(net_errno::EADDRNOTAVAIL)
    }

    fn is_port_bound_any_addr(
        &self,
        ip_version: u8,
        ip: &IpAddrBytes,
        port: u16,
        shard_ports: &[(IpAddrBytes, u16)],
    ) -> bool {
        for (&(ver, addr, p), holders) in &self.bound_ports {
            if p != port {
                continue;
            }
            // Promoted sockets are checked via `shard_ports` using their live TCP state so
            // dead/reset promoted sockets do not block ephemeral port allocation.
            let has_unpromoted = holders
                .iter()
                .any(|hid| self.sockets.get(hid).is_some_and(|s| s.promoted.is_none()));
            if !has_unpromoted {
                continue;
            }
            if ver == ip_version && (addr == ip.bytes || addr == [0u8; 16] || ip.is_unspecified()) {
                return true;
            }
            // Dual-stack wildcard :: overlaps IPv4 ports when IPV6_V6ONLY == false.
            if ver == 6 && ip_version == 4 && addr == [0u8; 16] {
                return true;
            }
        }
        for &(ex_ip, p) in shard_ports {
            if p == port && addrs_overlap(ip, false, &ex_ip) {
                return true;
            }
        }
        false
    }

    fn match_listener(&self, dst_ip: &IpAddrBytes, dst_port: u16, flow_hash: u64) -> Option<u32> {
        let mut exact_matches: Vec<u32> = Vec::new();
        let mut wildcard_matches: Vec<u32> = Vec::new();
        let mut any_destination: Option<u32> = None;

        for s in self.sockets.values() {
            if !s.listening || s.shutdown_rd {
                continue;
            }
            if s.any_destination {
                let family_ok = if dst_ip.version == 4 {
                    s.domain == AF_INET as u8 || !s.sockopts.ipv6_v6only
                } else {
                    s.domain == AF_INET6 as u8
                };
                if family_ok && any_destination.is_none_or(|id| s.id < id) {
                    any_destination = Some(s.id);
                }
                continue;
            }
            if s.bound_port != dst_port {
                continue;
            }
            let Some(bip) = s.bound_ip else {
                continue;
            };
            if dst_ip.version == 4 {
                if bip.version == 4 {
                    if bip.v4_octets() == dst_ip.v4_octets() {
                        exact_matches.push(s.id);
                    } else if bip.is_unspecified() {
                        wildcard_matches.push(s.id);
                    }
                } else if bip.version == 6 && !s.sockopts.ipv6_v6only {
                    // RFC 3493 dual-stack: :: or ::ffff:0.0.0.0 or ::ffff:a.b.c.d!
                    if let Some(mapped) = bip.to_v4_mapped() {
                        if mapped.octets() == dst_ip.v4_octets() {
                            exact_matches.push(s.id);
                        } else if mapped.is_unspecified() {
                            wildcard_matches.push(s.id);
                        }
                    } else if bip.is_unspecified() {
                        wildcard_matches.push(s.id);
                    }
                }
            } else if bip.version == 6 {
                // Pure IPv6 destination never matches an IPv4-mapped bound socket!
                if bip.to_v4_mapped().is_some() {
                    continue;
                }
                if bip.bytes == dst_ip.bytes {
                    exact_matches.push(s.id);
                } else if bip.is_unspecified() {
                    wildcard_matches.push(s.id);
                }
            }
        }

        let pool = if !exact_matches.is_empty() {
            exact_matches.sort_unstable();
            exact_matches
        } else if !wildcard_matches.is_empty() {
            wildcard_matches.sort_unstable();
            wildcard_matches
        } else {
            return any_destination;
        };

        // SO_REUSEPORT deterministic distribution across listeners by flow hash!
        let chosen = (flow_hash as usize) % pool.len();
        Some(pool[chosen])
    }
}

/// Snapshot of the entire sharded [`TcpEngine`] (control listeners + all shard columns + CoW extents).
#[derive(Clone, Debug)]
pub struct TcpEngineSnapshot {
    pub num_shards: usize,
    pub schema_version: NetSchemaVersion,
    pub v3_activated: bool,
    pub sandbox_epoch: u64,
    /// Monotonic clock value in microseconds on the source host when this snapshot was captured
    /// (`None` for legacy snapshots that did not record a clock base).
    pub clock_base_us: Option<u64>,
    pub next_control_id: u32,
    pub ephemeral_cursor: u16,
    pub port_range: (u16, u16),
    pub control_sockets: Vec<ControlSocketState>,
    pub shards: Vec<ShardSnapshot>,
}

/// Sharded multi-core TCP engine.
pub struct TcpEngine {
    shards: Vec<CacheAligned<Mutex<TcpShard>>>,
    /// Per-shard fast-path hint set to `true` whenever a connection is allocated/restored in the
    /// shard and cleared under the shard lock once `live_count() == 0`. Avoids locking idle shards
    /// during `flush_all_pending_tx`, `poll_all_timers`, and `next_timer_deadline_us`.
    shard_active: Vec<AtomicBool>,
    shard_mask: usize,
    control: RwLock<ControlTable>,
    config: TcpConfig,
    syn_cookie_secret: SynCookieSecret,
    sandbox_epoch: AtomicU64,
    // Global counters (atomic, lock-free):
    pub passive_attempts: AtomicU64,
    pub passive_failed_attempts: AtomicU64,
    pub listen_drops: AtomicU64,
    pub syn_cookies_sent: AtomicU64,
    pub syn_cookies_accepted: AtomicU64,
    pub syn_cookies_rejected: AtomicU64,
    somaxconn: AtomicU32,
    timer_armed: std::sync::Arc<AtomicU64>,
}

impl TcpEngine {
    pub fn new(num_shards: usize, cap_per_shard: usize, config: TcpConfig) -> Self {
        let count = num_shards.next_power_of_two().max(1);
        let timer_armed = std::sync::Arc::new(AtomicU64::new(u64::MAX));
        let mut shards = Vec::with_capacity(count);
        let mut shard_active = Vec::with_capacity(count);
        for id in 0..count {
            let mut shard = TcpShard::with_capacity(id as u16, cap_per_shard, config);
            shard.timer_armed = std::sync::Arc::clone(&timer_armed);
            shards.push(CacheAligned::new(Mutex::new(shard)));
            shard_active.push(AtomicBool::new(false));
        }
        Self {
            shards,
            shard_active,
            shard_mask: count - 1,
            control: RwLock::new(ControlTable::new((32_768, 60_999))),
            config,
            syn_cookie_secret: SynCookieSecret::default(),
            sandbox_epoch: AtomicU64::new(1),
            passive_attempts: AtomicU64::new(0),
            passive_failed_attempts: AtomicU64::new(0),
            listen_drops: AtomicU64::new(0),
            syn_cookies_sent: AtomicU64::new(0),
            syn_cookies_accepted: AtomicU64::new(0),
            syn_cookies_rejected: AtomicU64::new(0),
            somaxconn: AtomicU32::new(4096),
            timer_armed,
        }
    }

    #[inline]
    pub fn timer_armed(&self) -> &std::sync::Arc<AtomicU64> {
        &self.timer_armed
    }

    #[inline]
    pub fn num_shards(&self) -> usize {
        self.shards.len()
    }

    #[inline]
    pub fn config(&self) -> TcpConfig {
        self.config
    }

    #[inline]
    pub fn shard_for_hash(&self, hash: u64) -> usize {
        (hash as usize) & self.shard_mask
    }

    #[inline]
    pub fn shard_for_tuple(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
    ) -> usize {
        let h = flow_hash_from_tuple(local_ip, remote_ip, local_port, remote_port);
        self.shard_for_hash(h)
    }

    /// Direct lock access to a single shard (used by multi-core benchmarks and batch workers).
    #[inline]
    pub fn lock_shard(&self, shard_idx: usize) -> std::sync::MutexGuard<'_, TcpShard> {
        self.shards[shard_idx]
            .0
            .lock()
            .expect("shard mutex poisoned")
    }

    /// Check whether any active shard has a live connection (including `TIME_WAIT` and
    /// `FIN_WAIT2`) conflicting with binding `(ip, port)`. MUST be called with NO `control` lock held.
    fn has_shard_port_conflict(
        &self,
        ip: &IpAddrBytes,
        port: u16,
        reuse_addr: bool,
        reuse_port: bool,
        v6only: bool,
    ) -> bool {
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            if self
                .lock_shard(i)
                .has_port_conflict(ip, port, reuse_addr, reuse_port, v6only)
            {
                return true;
            }
        }
        false
    }

    /// Collect all `(local_ip, local_port)` pairs currently held by live non-closed connections
    /// across active shards. MUST be called with NO `control` lock held.
    fn collect_shard_local_ports(&self) -> Vec<(IpAddrBytes, u16)> {
        let mut out = Vec::new();
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            self.lock_shard(i).collect_local_ports(&mut out);
        }
        out
    }

    pub fn set_local_port_range(&self, lo: u16, hi: u16) {
        let mut ctrl = self.control.write().unwrap();
        ctrl.port_range = (lo.max(1024), hi.max(lo.max(1024)));
        if ctrl.ephemeral_cursor < ctrl.port_range.0 || ctrl.ephemeral_cursor > ctrl.port_range.1 {
            ctrl.ephemeral_cursor = ctrl.port_range.0;
        }
    }

    pub fn set_somaxconn(&self, val: u32) {
        self.somaxconn.store(val.max(1), Ordering::Relaxed);
    }

    pub fn sandbox_epoch(&self) -> SandboxEpoch {
        SandboxEpoch(self.sandbox_epoch.load(Ordering::Acquire))
    }

    /// Directly create a pre-established connection in its flow-hash shard (benchmarks & fast tests).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_established(
        &self,
        local_ip: IpAddrBytes,
        local_port: u16,
        remote_ip: IpAddrBytes,
        remote_port: u16,
        iss: u32,
        irs: u32,
        now_us: u64,
    ) -> ConnHandle {
        let shard_idx = self.shard_for_tuple(&local_ip, local_port, &remote_ip, remote_port);
        let epoch = self.sandbox_epoch();
        let mut shard = self.lock_shard(shard_idx);
        self.shard_active[shard_idx].store(true, Ordering::SeqCst);
        shard.insert_established(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            iss,
            irs,
            epoch,
            now_us,
        )
    }

    // ========================================================================
    // Socket Lifecycle: socket, bind, listen, accept, connect, send, recv, close
    // ========================================================================

    pub fn socket(&self, domain: u16) -> Result<TcpSocketId, Errno> {
        if domain != AF_INET && domain != AF_INET6 {
            return Err(net_errno::EAFNOSUPPORT);
        }
        let mut ctrl = self.control.write().unwrap();
        let id = ctrl.next_id;
        ctrl.next_id = ctrl.next_id.checked_add(1).ok_or(Errno::ENOSPC)?;
        let sockopts = SocketOptions {
            rcvbuf: self.config.default_rcvbuf,
            sndbuf: self.config.default_sndbuf,
            ..Default::default()
        };
        ctrl.sockets.insert(
            id,
            ControlSocketState {
                id,
                domain: domain as u8,
                bound_ip: None,
                bound_port: 0,
                listening: false,
                any_destination: false,
                shutdown_rd: false,
                backlog: 0,
                syn_backlog: 128,
                accept_queue: VecDeque::new(),
                syn_children: Vec::new(),
                sockopts,
                quickack: false,
                linger2: DEFAULT_TCP_LINGER2_SECS,
                cc_algo: self.config.default_cc,
                defer_accept_secs: 0,
                syn_retries: 6,
                force_syn_cookies: false,
                sandbox_epoch: self.sandbox_epoch.load(Ordering::Acquire),
                promoted: None,
                inode: 0,
            },
        );
        Ok(TcpSocketId::Control(id))
    }

    /// Record the VFS socket inode (`FileDescription` handle) for `/proc/net/tcp{,6}`.
    pub fn set_inode(&self, sock: TcpSocketId, inode: u64) {
        match sock {
            TcpSocketId::Control(id) => {
                let promoted = {
                    let mut ctrl = self.control.write().unwrap();
                    let Some(s) = ctrl.sockets.get_mut(&id) else {
                        return;
                    };
                    s.inode = inode;
                    s.promoted
                };
                if let Some(h) = promoted {
                    self.lock_shard(h.shard as usize).set_inode(h, inode);
                }
            }
            TcpSocketId::Conn(h) => {
                self.lock_shard(h.shard as usize).set_inode(h, inode);
            }
        }
    }

    pub fn bind(&self, sock: TcpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        // Step 1: Validate socket state & family under control read lock, then drop lock so
        // shard checks never nest with `self.control`.
        let (reuse_addr, reuse_port, v6only) = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.bound_port != 0 || s.any_destination {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET as u8 && addr.ip.version != 4 {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET6 as u8 && addr.ip.version != 6 {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET6 as u8
                && s.sockopts.ipv6_v6only
                && addr.ip.to_v4_mapped().is_some()
            {
                return Err(net_errno::EADDRNOTAVAIL);
            }
            (
                s.sockopts.reuse_addr,
                s.sockopts.reuse_port,
                s.sockopts.ipv6_v6only,
            )
        };

        // Step 2: Check live shard connections (TIME_WAIT, FIN_WAIT2, ESTABLISHED, etc.)
        // without holding `self.control`.
        let shard_ports = if addr.port == 0 {
            self.collect_shard_local_ports()
        } else {
            if self.has_shard_port_conflict(&addr.ip, addr.port, reuse_addr, reuse_port, v6only) {
                return Err(net_errno::EADDRINUSE);
            }
            Vec::new()
        };

        // Step 3: Commit binding under `self.control` write lock.
        let mut ctrl = self.control.write().unwrap();
        let (reuse_addr, reuse_port) = {
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.bound_port != 0 || s.any_destination {
                return Err(Errno::EINVAL);
            }
            (s.sockopts.reuse_addr, s.sockopts.reuse_port)
        };

        let port = if addr.port == 0 {
            ctrl.alloc_ephemeral_port(&addr.ip, &shard_ports)
                .map_err(|_| net_errno::EADDRINUSE)?
        } else {
            // Check port conflicts against unpromoted control sockets (promoted sockets were
            // checked against their live TCP state in Step 2).
            let key = (addr.ip.version, addr.ip.bytes, addr.port);
            if let Some(holders) = ctrl.bound_ports.get(&key)
                && !holders.is_empty()
            {
                let all_allow_reuse = holders.iter().all(|&hid| {
                    ctrl.sockets
                        .get(&hid)
                        .map(|h| {
                            h.promoted.is_some()
                                || (reuse_port && h.sockopts.reuse_port)
                                || (reuse_addr && h.sockopts.reuse_addr && !h.listening)
                        })
                        .unwrap_or(true)
                });
                if !all_allow_reuse {
                    return Err(net_errno::EADDRINUSE);
                }
            }
            addr.port
        };

        ctrl.bound_ports
            .entry((addr.ip.version, addr.ip.bytes, port))
            .or_default()
            .push(id);
        let s = ctrl.sockets.get_mut(&id).unwrap();
        s.bound_ip = Some(addr.ip);
        s.bound_port = port;
        Ok(SocketAddr::new(addr.ip, port))
    }

    pub fn listen(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let max_backlog = self.somaxconn.load(Ordering::Relaxed);
        let eff_backlog = backlog.clamp(1, max_backlog);

        let needs_port_hint = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.any_destination {
                return Err(Errno::EINVAL);
            }
            s.bound_port == 0
        };
        let shard_ports = if needs_port_hint {
            self.collect_shard_local_ports()
        } else {
            Vec::new()
        };

        let mut ctrl = self.control.write().unwrap();

        let (needs_port, ip) = {
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.any_destination {
                return Err(Errno::EINVAL);
            }
            let default_ip = if s.domain == AF_INET as u8 {
                IpAddrBytes::UNSPEC_V4
            } else {
                IpAddrBytes::UNSPEC_V6
            };
            (s.bound_port == 0, s.bound_ip.unwrap_or(default_ip))
        };

        if needs_port {
            let port = ctrl.alloc_ephemeral_port(&ip, &shard_ports)?;
            ctrl.bound_ports
                .entry((ip.version, ip.bytes, port))
                .or_default()
                .push(id);
            let s = ctrl.sockets.get_mut(&id).unwrap();
            s.bound_ip = Some(ip);
            s.bound_port = port;
        }

        let s = ctrl.sockets.get_mut(&id).unwrap();
        s.listening = true;
        s.shutdown_rd = false;
        s.backlog = eff_backlog;
        s.syn_backlog = eff_backlog.max(1);
        Ok(())
    }

    /// Listen for connections to any destination address and port, for a gateway that
    /// terminates flows addressed to hosts the stack does not own. A bound listener that matches
    /// a SYN still wins. An accepted connection's local address ([`Self::getsockname`]) is the
    /// destination the peer dialled. `sock` must be unbound; it takes no port.
    pub fn listen_any_destination(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let max_backlog = self.somaxconn.load(Ordering::Relaxed);
        let eff_backlog = backlog.clamp(1, max_backlog);
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        if s.promoted.is_some() || s.listening || s.bound_port != 0 {
            return Err(Errno::EINVAL);
        }
        s.listening = true;
        s.any_destination = true;
        s.shutdown_rd = false;
        s.backlog = eff_backlog;
        s.syn_backlog = eff_backlog;
        Ok(())
    }

    /// Pop the next established child connection from a listener's accept queue.
    pub fn accept(&self, sock: TcpSocketId) -> Result<(TcpSocketId, SocketAddr), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let child = {
            let mut ctrl = self.control.write().unwrap();
            let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
            if !s.listening {
                return Err(Errno::EINVAL);
            }
            if let Some(c) = s.accept_queue.pop_front() {
                c
            } else if s.shutdown_rd {
                return Err(Errno::EINVAL);
            } else {
                return Err(Errno::EAGAIN);
            }
        };
        // Lock ONLY the child's shard after dropping `control` lock!
        let mut shard = self.lock_shard(child.shard as usize);
        shard.mark_accepted(child);
        let tuple = shard.tuple(child).ok_or(net_errno::ECONNABORTED)?;
        let peer = SocketAddr::new(tuple.remote_addr(), tuple.remote_port);
        Ok((TcpSocketId::Conn(child), peer))
    }

    /// Active open (`connect`) with RFC 3493 dual-stack resolution and ephemeral port selection.
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        &self,
        sock: TcpSocketId,
        remote: SocketAddr,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<ConnHandle, Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(net_errno::EISCONN);
        };

        // Snapshot live shard local ports before acquiring `self.control` when an ephemeral
        // port will be allocated, preserving the strict control/shard lock non-nesting rule.
        let needs_ephemeral = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            !s.listening && s.promoted.is_none() && s.bound_port == 0
        };
        let shard_ports = if needs_ephemeral {
            self.collect_shard_local_ports()
        } else {
            Vec::new()
        };

        // Step 1: Validate dual-stack addressing & allocate ephemeral port under control lock.
        let (
            local_ip,
            local_port,
            wire_remote_ip,
            domain,
            opts_row,
            rcvbuf,
            sndbuf,
            cc_algo,
            ttl,
            inode,
        ) = {
            let mut ctrl = self.control.write().unwrap();
            let (domain, bound_ip, bound_port, v6only, listening, promoted) = {
                let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
                (
                    s.domain,
                    s.bound_ip,
                    s.bound_port,
                    s.sockopts.ipv6_v6only,
                    s.listening,
                    s.promoted,
                )
            };
            if listening {
                return Err(Errno::EINVAL);
            }
            if let Some(h) = promoted {
                return Ok(h);
            }

            // Resolve wire IP version (RFC 3493 IPv4-mapped IPv6 handling!).
            // On Linux, connecting TCP to an unspecified address (`0.0.0.0`, `::`,
            // or `::ffff:0.0.0.0`) targets loopback (`127.0.0.1` / `::1`).
            let (wire_remote_ip, resolved_local_ip) = if domain == AF_INET as u8 {
                if remote.ip.version != 4 {
                    return Err(net_errno::EAFNOSUPPORT);
                }
                let eff_remote = if remote.ip.is_unspecified() {
                    IpAddrBytes::LOOPBACK_V4
                } else {
                    remote.ip
                };
                let lip = match bound_ip {
                    Some(ip) if !ip.is_unspecified() => ip,
                    _ if eff_remote.is_loopback() => IpAddrBytes::LOOPBACK_V4,
                    _ => IpAddrBytes::from_v4(default_local_v4),
                };
                (eff_remote, lip)
            } else {
                // AF_INET6 socket:
                if remote.ip.version == 4 {
                    return Err(net_errno::EAFNOSUPPORT);
                }
                if let Some(mapped_v4) = remote.ip.to_v4_mapped() {
                    if v6only {
                        return Err(net_errno::ENETUNREACH);
                    }
                    let eff_v4 = if mapped_v4.is_unspecified() {
                        Ipv4Addr::LOCALHOST
                    } else {
                        mapped_v4
                    };
                    // If bound to a pure IPv6 non-wildcard address, cannot connect to IPv4!
                    let lip = match bound_ip {
                        Some(bip) if !bip.is_unspecified() => {
                            let Some(bound_v4) = bip.to_v4_mapped() else {
                                return Err(net_errno::ENETUNREACH);
                            };
                            if bound_v4.is_unspecified() {
                                if eff_v4.is_loopback() {
                                    IpAddrBytes::LOOPBACK_V4
                                } else {
                                    IpAddrBytes::from_v4(default_local_v4)
                                }
                            } else {
                                IpAddrBytes::from_v4(bound_v4)
                            }
                        }
                        _ => {
                            if eff_v4.is_loopback() {
                                IpAddrBytes::LOOPBACK_V4
                            } else {
                                IpAddrBytes::from_v4(default_local_v4)
                            }
                        }
                    };
                    (IpAddrBytes::from_v4(eff_v4), lip)
                } else {
                    let eff_remote = if remote.ip.is_unspecified() {
                        IpAddrBytes::LOOPBACK_V6
                    } else {
                        remote.ip
                    };
                    // Pure IPv6 destination: reject if bound to IPv4-mapped address!
                    let lip = match bound_ip {
                        Some(bip) if bip.to_v4_mapped().is_some() => {
                            return Err(net_errno::EAFNOSUPPORT);
                        }
                        Some(bip) if !bip.is_unspecified() => bip,
                        _ if eff_remote.is_loopback() => IpAddrBytes::LOOPBACK_V6,
                        _ => IpAddrBytes::v6(default_local_v6),
                    };
                    (eff_remote, lip)
                }
            };

            let local_port = if bound_port != 0 {
                bound_port
            } else {
                let p = ctrl.alloc_ephemeral_port(&resolved_local_ip, &shard_ports)?;
                ctrl.bound_ports
                    .entry((resolved_local_ip.version, resolved_local_ip.bytes, p))
                    .or_default()
                    .push(id);
                let s = ctrl.sockets.get_mut(&id).unwrap();
                s.bound_ip = Some(resolved_local_ip);
                s.bound_port = p;
                p
            };

            let s = ctrl.sockets.get(&id).unwrap();
            let ttl = if wire_remote_ip.version == 4 {
                s.sockopts.ip_ttl.clamp(1, 255) as u8
            } else {
                s.sockopts.ipv6_unicast_hops.clamp(1, 255) as u8
            };
            (
                resolved_local_ip,
                local_port,
                wire_remote_ip,
                domain,
                s.to_tcp_opts_row(),
                s.sockopts.rcvbuf,
                s.sockopts.sndbuf,
                s.cc_algo,
                ttl,
                s.inode,
            )
        };

        // Step 2: Allocate & initiate connect inside target flow-hash shard (control lock dropped!).
        let shard_idx = self.shard_for_tuple(&local_ip, local_port, &wire_remote_ip, remote.port);
        let epoch = self.sandbox_epoch();
        let h = {
            let mut shard = self.lock_shard(shard_idx);
            // Publish `shard_active` with `SeqCst` *before* `initiate_connect` arms any RTO timer
            // so `park_timers` (`reset_timer_armed(SeqCst)` + `next_timer_deadline_us` `SeqCst`
            // load) can never observe `shard_active == false` after `arm_timer` runs.
            self.shard_active[shard_idx].store(true, Ordering::SeqCst);
            let h = shard.alloc_slot(rcvbuf, sndbuf);
            if inode != 0 {
                shard.set_inode(h, inode);
            }
            let _ = shard.set_opts_row(h, opts_row, now_us, sink);
            let _ = shard.set_congestion_algo(h, cc_algo);
            let _ = shard.set_ttl(h, ttl);
            shard.initiate_connect(
                h,
                local_ip,
                local_port,
                wire_remote_ip,
                remote.port,
                domain,
                epoch,
                now_us,
                sink,
            )?;
            h
        };

        // Step 3: Record promotion in control table (shard lock dropped!).
        {
            let mut ctrl = self.control.write().unwrap();
            let extra = if let Some(s) = ctrl.sockets.get_mut(&id) {
                s.promoted = Some(h);
                let mut e = TcpConnExtraOpts::from_options(&s.sockopts);
                e.tcp_linger2 = s.linger2;
                e
            } else {
                TcpConnExtraOpts::default()
            };
            if !extra.is_default() {
                ctrl.conn_extra_opts.insert(h, extra);
            }
        }
        Ok(h)
    }

    /// Resolve a `TcpSocketId` to its sharded `ConnHandle` if promoted or directly a `Conn`.
    pub fn resolve_conn(&self, sock: TcpSocketId) -> Option<ConnHandle> {
        match sock {
            TcpSocketId::Conn(h) => Some(h),
            TcpSocketId::Control(id) => {
                let ctrl = self.control.read().unwrap();
                ctrl.sockets.get(&id).and_then(|s| s.promoted)
            }
        }
    }

    pub fn send(
        &self,
        sock: TcpSocketId,
        data: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        let Some(h) = self.resolve_conn(sock) else {
            return Err(Errno::EPIPE);
        };
        self.lock_shard(h.shard as usize)
            .send(h, data, now_us, sink)
    }

    pub fn recv(
        &self,
        sock: TcpSocketId,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        let Some(h) = self.resolve_conn(sock) else {
            return Err(net_errno::ENOTCONN);
        };
        self.lock_shard(h.shard as usize)
            .recv(h, dst, peek, now_us, sink)
    }

    pub fn shutdown(
        &self,
        sock: TcpSocketId,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<DeferredActions, Errno> {
        let mut actions = DeferredActions::new();
        if let Some(h) = self.resolve_conn(sock) {
            if matches!(self.state(sock), Some(TcpState::TimeWait)) {
                return Err(net_errno::ENOTCONN);
            }
            self.lock_shard(h.shard as usize).shutdown(
                h,
                shut_rd,
                shut_wr,
                now_us,
                sink,
                &mut actions,
            )?;
            return Ok(actions);
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        if s.listening {
            if !shut_rd {
                return Ok(actions);
            }
            s.shutdown_rd = true;
            let accept_queue = std::mem::take(&mut s.accept_queue);
            let syn_children = std::mem::take(&mut s.syn_children);
            drop(ctrl);
            for child in accept_queue {
                self.lock_shard(child.shard as usize).abort_with_rst(
                    child,
                    now_us,
                    sink,
                    &mut actions,
                );
            }
            for child in syn_children {
                self.lock_shard(child.shard as usize).abort_with_rst(
                    child,
                    now_us,
                    sink,
                    &mut actions,
                );
            }
            actions.push_wake(sock.wait_token(), Readiness::IN | Readiness::HUP);
            return Ok(actions);
        }
        Err(net_errno::ENOTCONN)
    }

    /// Clean up a failed `connect()` on a control socket: free the promoted shard slot,
    /// release any bound local port, and reset the control socket back to unconnected so
    /// subsequent `bind()` / `connect()` calls succeed.
    pub fn disconnect_failed_connect(&self, sock: TcpSocketId) -> Option<ConnHandle> {
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let promoted = {
            let mut ctrl = self.control.write().unwrap();
            let (h, bound_ip, bound_port) = {
                let s = ctrl.sockets.get_mut(&id)?;
                let h = s.promoted.take()?;
                let bip = s.bound_ip.take();
                let bp = s.bound_port;
                s.bound_port = 0;
                (h, bip, bp)
            };
            ctrl.conn_extra_opts.remove(&h);
            if bound_port != 0
                && let Some(ip) = bound_ip
                && let Some(vec) = ctrl
                    .bound_ports
                    .get_mut(&(ip.version, ip.bytes, bound_port))
            {
                vec.retain(|&x| x != id);
                if vec.is_empty() {
                    ctrl.bound_ports.remove(&(ip.version, ip.bytes, bound_port));
                }
            }
            h
        };
        self.lock_shard(promoted.shard as usize).free_slot(promoted);
        Some(promoted)
    }

    pub fn close(
        &self,
        sock: TcpSocketId,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<DeferredActions, Errno> {
        let mut actions = DeferredActions::new();
        match sock {
            TcpSocketId::Conn(h) => {
                self.lock_shard(h.shard as usize)
                    .close(h, now_us, sink, &mut actions)?;
                self.control.write().unwrap().conn_extra_opts.remove(&h);
                Ok(actions)
            }
            TcpSocketId::Control(id) => {
                let removed = {
                    let mut ctrl = self.control.write().unwrap();
                    let s = ctrl.sockets.remove(&id).ok_or(Errno::EBADF)?;
                    if let Some(h) = s.promoted {
                        ctrl.conn_extra_opts.remove(&h);
                    }
                    if s.bound_port != 0
                        && let Some(ip) = s.bound_ip
                        && let Some(vec) =
                            ctrl.bound_ports
                                .get_mut(&(ip.version, ip.bytes, s.bound_port))
                    {
                        vec.retain(|&x| x != id);
                        if vec.is_empty() {
                            ctrl.bound_ports
                                .remove(&(ip.version, ip.bytes, s.bound_port));
                        }
                    }
                    s
                };
                // Close promoted connection or abort any unaccepted / half-open listener children
                // with RST (control lock dropped!).
                if let Some(h) = removed.promoted {
                    let _ = self
                        .lock_shard(h.shard as usize)
                        .close(h, now_us, sink, &mut actions);
                }
                for child in removed.accept_queue {
                    self.lock_shard(child.shard as usize).abort_with_rst(
                        child,
                        now_us,
                        sink,
                        &mut actions,
                    );
                }
                for child in removed.syn_children {
                    self.lock_shard(child.shard as usize).abort_with_rst(
                        child,
                        now_us,
                        sink,
                        &mut actions,
                    );
                }
                actions.push_wake(TcpSocketId::Control(id).wait_token(), Readiness::HUP);
                Ok(actions)
            }
        }
    }

    pub fn state(&self, sock: TcpSocketId) -> Option<TcpState> {
        if let Some(h) = self.resolve_conn(sock) {
            return self.lock_shard(h.shard as usize).state(h);
        }
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let ctrl = self.control.read().unwrap();
        ctrl.sockets.get(&id).map(|s| {
            if s.listening && !s.shutdown_rd {
                TcpState::Listen
            } else {
                TcpState::Closed
            }
        })
    }

    pub fn local_addr(&self, sock: TcpSocketId) -> Option<SocketAddr> {
        if let Some(h) = self.resolve_conn(sock) {
            let t = self.lock_shard(h.shard as usize).tuple(h)?;
            return Some(SocketAddr::new(t.local_addr(), t.local_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id)?;
        Some(SocketAddr::new(
            s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
                IpAddrBytes::UNSPEC_V4
            } else {
                IpAddrBytes::UNSPEC_V6
            }),
            s.bound_port,
        ))
    }

    pub fn peer_addr(&self, sock: TcpSocketId) -> Option<SocketAddr> {
        let h = self.resolve_conn(sock)?;
        let t = self.lock_shard(h.shard as usize).tuple(h)?;
        if t.remote_port == 0 {
            None
        } else {
            Some(SocketAddr::new(t.remote_addr(), t.remote_port))
        }
    }

    /// Return the local bound address of `sock` (`getsockname(2)`), mapping dual-stack
    /// IPv4 connections on `AF_INET6` sockets to RFC 4291 IPv4-mapped IPv6 addresses.
    pub fn getsockname(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            let t = self
                .lock_shard(h.shard as usize)
                .tuple(h)
                .ok_or(Errno::EBADF)?;
            let ip = if t.domain == AF_INET6 as u8 && t.ip_version == 4 {
                IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(t.local_addr().v4_octets()))
            } else {
                t.local_addr()
            };
            return Ok(SocketAddr::new(ip, t.local_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
        let ip = s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
            IpAddrBytes::UNSPEC_V4
        } else {
            IpAddrBytes::UNSPEC_V6
        });
        let ip = if s.domain == AF_INET6 as u8 && ip.version == 4 {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(ip.v4_octets()))
        } else {
            ip
        };
        Ok(SocketAddr::new(ip, s.bound_port))
    }

    /// Return the connected peer address of `sock` (`getpeername(2)`), mapping dual-stack
    /// IPv4 peers on `AF_INET6` sockets to RFC 4291 IPv4-mapped IPv6 addresses.
    pub fn getpeername(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            let shard = self.lock_shard(h.shard as usize);
            let state = shard.state(h).ok_or(Errno::EBADF)?;
            let t = shard.tuple(h).ok_or(Errno::EBADF)?;
            if t.remote_port == 0
                || matches!(
                    state,
                    TcpState::Closed | TcpState::Listen | TcpState::SynSent
                )
            {
                return Err(net_errno::ENOTCONN);
            }
            let ip = if t.domain == AF_INET6 as u8 && t.ip_version == 4 {
                IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(t.remote_addr().v4_octets()))
            } else {
                t.remote_addr()
            };
            return Ok(SocketAddr::new(ip, t.remote_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        if !ctrl.sockets.contains_key(&id) {
            return Err(Errno::EBADF);
        }
        Err(net_errno::ENOTCONN)
    }

    /// Return the number of unread bytes in `sock`'s receive buffer (`FIONREAD`/`SIOCINQ`).
    ///
    /// Matches Linux `tcp_ioctl(SIOCINQ)`: returns `EINVAL` on a listening socket.
    /// Check whether `TCP_INQ` cmsg reporting is enabled on `sock`.
    pub fn tcp_inq_enabled(&self, sock: TcpSocketId) -> bool {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .is_some_and(|e| e.tcp_inq);
        }
        let TcpSocketId::Control(id) = sock else {
            return false;
        };
        self.control
            .read()
            .unwrap()
            .sockets
            .get(&id)
            .is_some_and(|s| s.sockopts.tcp_inq)
    }

    /// Check whether `SO_TIMESTAMP` cmsg reporting is enabled on `sock`.
    pub fn tcp_timestamp_enabled(&self, sock: TcpSocketId) -> bool {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .is_some_and(|e| e.timestamp);
        }
        let TcpSocketId::Control(id) = sock else {
            return false;
        };
        self.control
            .read()
            .unwrap()
            .sockets
            .get(&id)
            .is_some_and(|s| s.sockopts.timestamp)
    }

    pub fn unread_bytes(&self, sock: TcpSocketId) -> Result<usize, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .lock_shard(h.shard as usize)
                .unread_bytes(h)
                .ok_or(Errno::EBADF);
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
        if s.listening {
            return Err(Errno::EINVAL);
        }
        Ok(0)
    }

    pub fn poll_readiness(&self, sock: TcpSocketId) -> Readiness {
        if let Some(h) = self.resolve_conn(sock) {
            return self.lock_shard(h.shard as usize).poll_readiness(h);
        }
        let TcpSocketId::Control(id) = sock else {
            return Readiness::NVAL;
        };
        let ctrl = self.control.read().unwrap();
        let Some(s) = ctrl.sockets.get(&id) else {
            return Readiness::NVAL;
        };
        if s.listening {
            let mut r = Readiness::EMPTY;
            if !s.accept_queue.is_empty() {
                r |= Readiness::IN;
            }
            if s.shutdown_rd {
                r |= Readiness::IN | Readiness::HUP;
            }
            return r;
        }
        Readiness::OUT | Readiness::HUP
    }

    pub fn tcp_info(&self, sock: TcpSocketId, now_us: u64) -> Option<TcpInfo> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).tcp_info(h, now_us)
    }

    pub fn hot_row(&self, sock: TcpSocketId) -> Option<TcpHotRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).hot_row(h)
    }

    pub fn warm_row(&self, sock: TcpSocketId) -> Option<SackCubicRackRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).warm_row(h)
    }

    pub fn tuple_row(&self, sock: TcpSocketId) -> Option<ConnTupleRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).tuple(h)
    }

    /// Force SYN cookies on a specific listener (for deterministic SYN cookie testing).
    pub fn set_listener_force_syn_cookies(
        &self,
        sock: TcpSocketId,
        enabled: bool,
    ) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        s.force_syn_cookies = enabled;
        Ok(())
    }

    /// Set custom SYN-queue backlog cap on a listener (for testing SYN-queue overflow -> SYN cookies).
    pub fn set_listener_syn_backlog(&self, sock: TcpSocketId, cap: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        s.syn_backlog = cap;
        Ok(())
    }

    // ========================================================================
    // Socket Options (`setsockopt` / `getsockopt` bridging `crate::sockopt`)
    // ========================================================================

    pub fn setsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        // Extended TCP options beyond the 27-entry core `sockopt/` registry:
        if level == IPPROTO_TCP {
            match optname {
                TCP_QUICKACK => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let on = i32::from_ne_bytes(val[..4].try_into().unwrap()) != 0;
                    if let Some(h) = self.resolve_conn(sock) {
                        let mut shard = self.lock_shard(h.shard as usize);
                        let mut o = shard.opts_row(h).ok_or(Errno::EBADF)?;
                        if on {
                            o.opt_flags |= OPT_FLAG_QUICKACK;
                        } else {
                            o.opt_flags &= !OPT_FLAG_QUICKACK;
                        }
                        return shard.set_opts_row(h, o, now_us, sink);
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.quickack = on;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_LINGER2 => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let raw = i32::from_ne_bytes(val[..4].try_into().unwrap());
                    let stored = if raw < 0 {
                        -1
                    } else if raw == 0 || raw > DEFAULT_TCP_LINGER2_SECS {
                        DEFAULT_TCP_LINGER2_SECS
                    } else {
                        raw
                    };
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        let entry = ctrl.conn_extra_opts.entry(h).or_default();
                        entry.tcp_linger2 = stored;
                        if entry.is_default() {
                            ctrl.conn_extra_opts.remove(&h);
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.linger2 = stored;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_CONGESTION => {
                    let s = core::str::from_utf8(val).map_err(|_| Errno::EINVAL)?;
                    let algo = CongestionAlgo::parse_name(s).ok_or(Errno::ENOENT)?;
                    if let Some(h) = self.resolve_conn(sock) {
                        return self
                            .lock_shard(h.shard as usize)
                            .set_congestion_algo(h, algo);
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.cc_algo = algo;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_DEFER_ACCEPT => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let secs = i32::from_ne_bytes(val[..4].try_into().unwrap()).max(0) as u32;
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.conn_extra_opts.entry(h).or_default().tcp_defer_accept = secs;
                        if let TcpSocketId::Control(id) = sock
                            && let Some(s) = ctrl.sockets.get_mut(&id)
                        {
                            s.defer_accept_secs = secs;
                            s.sockopts.tcp_defer_accept = secs;
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
                        s.defer_accept_secs = secs;
                        s.sockopts.tcp_defer_accept = secs;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_SYNCNT => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let cnt = i32::from_ne_bytes(val[..4].try_into().unwrap());
                    if !(1..=127).contains(&cnt) {
                        return Err(Errno::EINVAL);
                    }
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let mut shard = self.lock_shard(h.shard as usize);
                            let mut o = shard.opts_row(h).ok_or(Errno::EBADF)?;
                            o.syn_retries = cnt as u8;
                            shard.set_opts_row(h, o, now_us, sink)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.conn_extra_opts.entry(h).or_default().tcp_syncnt = cnt as u8;
                        if let TcpSocketId::Control(id) = sock
                            && let Some(s) = ctrl.sockets.get_mut(&id)
                        {
                            s.syn_retries = cnt as u8;
                            s.sockopts.tcp_syncnt = cnt as u8;
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
                        s.syn_retries = cnt as u8;
                        s.sockopts.tcp_syncnt = cnt as u8;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                _ => {}
            }
        }

        if let Some(h) = self.resolve_conn(sock) {
            let prev_extra = self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .copied()
                .unwrap_or_default();
            let new_extra = {
                let mut shard = self.lock_shard(h.shard as usize);
                let tuple = shard.tuple(h).ok_or(Errno::EBADF)?;
                let o_row = shard.opts_row(h).ok_or(Errno::EBADF)?;
                let meta = shard.buf_meta_row(h).ok_or(Errno::EBADF)?;
                let mut adapter = ConnSockoptAdapter::from_rows(
                    &tuple,
                    &o_row,
                    &meta,
                    &prev_extra,
                    shard.tcp_info(h, now_us),
                );
                sockopt::setsockopt(&mut adapter, level, optname, val)?;
                let new_row = adapter.to_opts_row(o_row);
                shard.set_opts_row(h, new_row, now_us, sink)?;
                if adapter.sndbuf_changed {
                    shard.set_sndbuf(h, adapter.opts.sndbuf)?;
                }
                if adapter.rcvbuf_changed {
                    shard.set_rcvbuf(h, adapter.opts.rcvbuf, now_us, sink)?;
                }
                let new_ttl = if tuple.ip_version == 4 {
                    adapter.opts.ip_ttl.clamp(1, 255) as u8
                } else {
                    adapter.opts.ipv6_unicast_hops.clamp(1, 255) as u8
                };
                if new_ttl != tuple.ttl {
                    shard.set_ttl(h, new_ttl)?;
                }
                let mut extra = TcpConnExtraOpts::from_options(&adapter.opts);
                extra.tcp_linger2 = prev_extra.tcp_linger2;
                extra
            };
            if new_extra != prev_extra {
                let mut ctrl = self.control.write().unwrap();
                if new_extra.is_default() {
                    ctrl.conn_extra_opts.remove(&h);
                } else {
                    ctrl.conn_extra_opts.insert(h, new_extra);
                }
            }
            return Ok(());
        }

        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        let mut adapter = ControlSockoptAdapter { state: s };
        sockopt::setsockopt(&mut adapter, level, optname, val)
    }

    pub fn getsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
        now_us: u64,
    ) -> Result<usize, Errno> {
        if level == IPPROTO_TCP {
            match optname {
                TCP_QUICKACK => {
                    let on = if let Some(h) = self.resolve_conn(sock) {
                        let o = self
                            .lock_shard(h.shard as usize)
                            .opts_row(h)
                            .ok_or(Errno::EBADF)?;
                        (o.opt_flags & OPT_FLAG_QUICKACK) != 0
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .quickack
                    } else {
                        return Err(Errno::EBADF);
                    };
                    return Ok(write_trunc_i32(out, i32::from(on)));
                }
                TCP_LINGER2 => {
                    let linger2 = if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        self.control
                            .read()
                            .unwrap()
                            .conn_extra_opts
                            .get(&h)
                            .map_or(DEFAULT_TCP_LINGER2_SECS, |e| e.tcp_linger2)
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .linger2
                    } else {
                        return Err(Errno::EBADF);
                    };
                    return Ok(write_trunc_i32(out, linger2));
                }
                TCP_CONGESTION => {
                    let algo = if let Some(h) = self.resolve_conn(sock) {
                        let t = self
                            .lock_shard(h.shard as usize)
                            .tuple(h)
                            .ok_or(Errno::EBADF)?;
                        CongestionAlgo::from_u8(t.cc_algo)
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .cc_algo
                    } else {
                        return Err(Errno::EBADF);
                    };
                    let bytes = algo.as_str().as_bytes();
                    const TCP_CA_NAME_MAX: usize = 16;
                    let mut buf = [0u8; TCP_CA_NAME_MAX];
                    let copy_n = bytes.len().min(TCP_CA_NAME_MAX - 1);
                    buf[..copy_n].copy_from_slice(&bytes[..copy_n]);
                    let n = out.len().min(TCP_CA_NAME_MAX);
                    out[..n].copy_from_slice(&buf[..n]);
                    return Ok(n);
                }
                _ => {}
            }
        }

        if let Some(h) = self.resolve_conn(sock) {
            let extra = self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .copied()
                .unwrap_or_default();
            let mut shard = self.lock_shard(h.shard as usize);
            let tuple = shard.tuple(h).ok_or(Errno::EBADF)?;
            let o_row = shard.opts_row(h).ok_or(Errno::EBADF)?;
            let meta = shard.buf_meta_row(h).ok_or(Errno::EBADF)?;
            let info = shard.tcp_info(h, now_us);
            let mut adapter = ConnSockoptAdapter::from_rows(&tuple, &o_row, &meta, &extra, info);
            if level == crate::abi::SOL_SOCKET && optname == 4
            /* SO_ERROR */
            {
                adapter.opts.last_error = shard.take_last_error(h);
            }
            if level == IPPROTO_TCP && optname == 2
            /* TCP_MAXSEG */
            && let Some(ti) = info
                && ti.tcpi_snd_mss > 0
            {
                adapter.opts.tcp_maxseg = ti.tcpi_snd_mss as i32;
            }
            if level == IPPROTO_TCP && is_tcp_int_sockopt(optname) && out.len() < 4 {
                let mut tmp = [0u8; 4];
                let got = sockopt::getsockopt(&mut adapter, level, optname, &mut tmp)?;
                let n = out.len().min(got);
                out[..n].copy_from_slice(&tmp[..n]);
                return Ok(n);
            }
            return sockopt::getsockopt(&mut adapter, level, optname, out);
        }

        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        let mut adapter = ControlSockoptAdapter { state: s };
        if level == IPPROTO_TCP && is_tcp_int_sockopt(optname) && out.len() < 4 {
            let mut tmp = [0u8; 4];
            let got = sockopt::getsockopt(&mut adapter, level, optname, &mut tmp)?;
            let n = out.len().min(got);
            out[..n].copy_from_slice(&tmp[..n]);
            return Ok(n);
        }
        sockopt::getsockopt(&mut adapter, level, optname, out)
    }

    // ========================================================================
    // Packet Ingress (Zero Global Lock on Established Fast Path!)
    // ========================================================================

    /// Route an incoming TCP segment to its flow-hash shard, handling listener lookup,
    /// backlog enforcement, stateless SYN cookies, TIME_WAIT reuse, and stateless RST.
    #[allow(clippy::too_many_arguments)]
    pub fn on_tcp_segment(
        &self,
        seg: &ParsedTcpSegment<'_>,
        dedicated_ingress: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
        batch_mode: bool,
    ) {
        let hash = flow_hash_from_tuple(&seg.dst_ip, &seg.src_ip, seg.dst_port, seg.src_port);
        let shard_idx = self.shard_for_hash(hash);

        // Fast path: acquire ONLY this flow's shard mutex!
        let outcome = {
            let mut shard = self.lock_shard(shard_idx);
            shard.on_segment(seg, now_us, sink, actions, batch_mode)
        };

        match outcome {
            SegmentOutcome::Handled => {}
            SegmentOutcome::PassiveEstablished { listener_id, child } => {
                // Enqueue child onto listener accept queue AFTER shard lock is dropped!
                let mut ctrl = self.control.write().unwrap();
                if let Some(l) = ctrl.sockets.get_mut(&listener_id) {
                    l.syn_children.retain(|&c| c != child);
                    if l.listening && !l.shutdown_rd && (l.accept_queue.len() as u32) < l.backlog {
                        l.accept_queue.push_back(child);
                        actions.push_wake(
                            TcpSocketId::Control(listener_id).wait_token(),
                            Readiness::IN,
                        );
                    } else {
                        self.listen_drops.fetch_add(1, Ordering::Relaxed);
                        drop(ctrl);
                        self.lock_shard(child.shard as usize)
                            .abort_with_rst(child, now_us, sink, actions);
                    }
                } else {
                    drop(ctrl);
                    self.lock_shard(child.shard as usize)
                        .abort_with_rst(child, now_us, sink, actions);
                }
            }
            SegmentOutcome::NoMatchingFlow | SegmentOutcome::TimeWaitReused => {
                self.handle_unmatched_segment(
                    shard_idx,
                    hash,
                    seg,
                    dedicated_ingress,
                    now_us,
                    sink,
                    actions,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_unmatched_segment(
        &self,
        shard_idx: usize,
        hash: u64,
        seg: &ParsedTcpSegment<'_>,
        dedicated_ingress: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) {
        // Never reply to RST with RST (RFC 9293).
        if (seg.flags & TCP_RST) != 0 {
            return;
        }

        // Lookup matching listener under read lock and snapshot its parameters, then drop lock!
        let listener_snapshot = {
            let ctrl = self.control.read().unwrap();
            ctrl.match_listener(&seg.dst_ip, seg.dst_port, hash)
                .and_then(|lid| {
                    let l = ctrl.sockets.get(&lid)?;
                    Some((
                        lid,
                        l.domain,
                        l.backlog,
                        l.syn_backlog,
                        l.accept_queue.len() as u32,
                        l.syn_children.len() as u32,
                        l.to_tcp_opts_row(),
                        l.sockopts.rcvbuf,
                        l.sockopts.sndbuf,
                        l.cc_algo,
                        l.force_syn_cookies,
                    ))
                })
        };

        let Some((
            lid,
            domain,
            backlog,
            syn_backlog,
            accept_len,
            syn_len,
            l_opts,
            l_rcvbuf,
            l_sndbuf,
            l_cc,
            force_cookies,
        )) = listener_snapshot
        else {
            // No listener -> send stateless RST (RFC 9293 §3.5.2)!
            let shard = self.lock_shard(shard_idx);
            if (seg.flags & TCP_ACK) != 0 {
                shard.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    seg.ack,
                    0,
                    false,
                    sink,
                );
            } else {
                let ack = seg.seq.wrapping_add(seg.seg_len());
                shard.emit_stateless_rst(
                    &seg.dst_ip,
                    &seg.src_ip,
                    seg.dst_port,
                    seg.src_port,
                    0,
                    ack,
                    true,
                    sink,
                );
            }
            return;
        };

        let is_bare_syn = (seg.flags & TCP_SYN) != 0 && (seg.flags & TCP_ACK) == 0;
        let is_bare_ack = (seg.flags & TCP_ACK) != 0 && (seg.flags & TCP_SYN) == 0;

        if is_bare_syn {
            // Reject non-unicast src/dst SYNs (gVisor TestListenNoAcceptNonUnicastV4/V6)!
            if seg.dst_ip.is_non_unicast() || seg.src_ip.is_non_unicast() {
                return;
            }
            self.passive_attempts.fetch_add(1, Ordering::Relaxed);

            // If accept queue is full: drop SYN! (gVisor TestListenBacklogFull)
            if accept_len >= backlog {
                self.listen_drops.fetch_add(1, Ordering::Relaxed);
                self.passive_failed_attempts.fetch_add(1, Ordering::Relaxed);
                return;
            }

            // Use stateless SYN cookies when SYN queue is full or forced!
            if force_cookies || syn_len >= syn_backlog {
                self.emit_syn_cookie_syn_ack(seg, &l_opts, l_rcvbuf, now_us, sink);
                self.syn_cookies_sent.fetch_add(1, Ordering::Relaxed);
                return;
            }

            // Normal passive open: allocate SynReceived child in target shard!
            let epoch = self.sandbox_epoch();
            let child = {
                let mut shard = self.lock_shard(shard_idx);
                self.shard_active[shard_idx].store(true, Ordering::SeqCst);
                shard.accept_passive_syn(
                    lid,
                    domain,
                    seg,
                    l_opts,
                    l_rcvbuf,
                    l_sndbuf,
                    l_cc,
                    dedicated_ingress,
                    epoch,
                    now_us,
                    sink,
                )
            };
            let mut ctrl = self.control.write().unwrap();
            if let Some(l) = ctrl.sockets.get_mut(&lid) {
                l.syn_children.push(child);
            }
            return;
        }

        if is_bare_ack {
            // Check stateless SYN cookie first!
            let tsecr = seg.options.timestamp.map(|(_, ecr)| ecr);
            if let Some(decoded) = self.syn_cookie_secret.verify(
                &seg.dst_ip,
                seg.dst_port,
                &seg.src_ip,
                seg.src_port,
                seg.seq,
                seg.ack,
                tsecr,
                now_us,
            ) {
                if accept_len >= backlog {
                    self.listen_drops.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                self.syn_cookies_accepted.fetch_add(1, Ordering::Relaxed);
                let epoch = self.sandbox_epoch();
                let child = {
                    let mut shard = self.lock_shard(shard_idx);
                    self.shard_active[shard_idx].store(true, Ordering::SeqCst);
                    shard.accept_syn_cookie_ack(
                        lid,
                        domain,
                        seg,
                        decoded.mss,
                        decoded.snd_wscale,
                        decoded.sack_permitted,
                        decoded.ts_enabled,
                        l_opts,
                        l_rcvbuf,
                        l_sndbuf,
                        l_cc,
                        dedicated_ingress,
                        epoch,
                        now_us,
                        sink,
                        actions,
                    )
                };
                let mut ctrl = self.control.write().unwrap();
                if let Some(l) = ctrl.sockets.get_mut(&lid) {
                    if l.listening && !l.shutdown_rd && (l.accept_queue.len() as u32) < l.backlog {
                        l.accept_queue.push_back(child);
                        actions.push_wake(TcpSocketId::Control(lid).wait_token(), Readiness::IN);
                    } else {
                        drop(ctrl);
                        self.lock_shard(child.shard as usize)
                            .abort_with_rst(child, now_us, sink, actions);
                    }
                } else {
                    drop(ctrl);
                    self.lock_shard(child.shard as usize)
                        .abort_with_rst(child, now_us, sink, actions);
                }
                return;
            }
            // Bare ACK hitting listener that is NOT a valid SYN cookie -> send RST (gVisor TestSendRstOnListenerRxAck)!
            self.syn_cookies_rejected.fetch_add(1, Ordering::Relaxed);
            let shard = self.lock_shard(shard_idx);
            shard.emit_stateless_rst(
                &seg.dst_ip,
                &seg.src_ip,
                seg.dst_port,
                seg.src_port,
                seg.ack,
                0,
                false,
                sink,
            );
        }
    }

    fn emit_syn_cookie_syn_ack(
        &self,
        seg: &ParsedTcpSegment<'_>,
        l_opts: &TcpOptsRow,
        l_rcvbuf: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) {
        let local_mss = {
            let ip_hdr = if seg.dst_ip.version == 4 { 20 } else { 40 };
            let raw = self.config.mtu.saturating_sub(ip_hdr + 20) as u16;
            if l_opts.maxseg_override > 0 {
                raw.min(l_opts.maxseg_override)
            } else {
                raw
            }
        };
        let peer_mss = seg.options.mss.unwrap_or(536).max(88);
        let eff_peer_mss = peer_mss.min(local_mss);
        let ts_neg = self.config.enable_timestamps && seg.options.timestamp.is_some();
        let wscale_neg =
            ts_neg && self.config.enable_window_scaling && seg.options.window_scale.is_some();
        let sack_neg = ts_neg && self.config.enable_sack && seg.options.sack_permitted;

        let (cookie_isn, cookie_tsval) = self.syn_cookie_secret.generate(
            &seg.dst_ip,
            seg.dst_port,
            &seg.src_ip,
            seg.src_port,
            seg.seq,
            eff_peer_mss,
            if wscale_neg {
                seg.options.window_scale
            } else {
                None
            },
            sack_neg,
            ts_neg,
            now_us,
        );

        let opts = TcpOptions {
            mss: Some(local_mss),
            window_scale: if wscale_neg {
                Some(self.config.rcv_wscale(l_rcvbuf, l_opts.opt_flags))
            } else {
                None
            },
            sack_permitted: sack_neg,
            timestamp: if ts_neg {
                Some((cookie_tsval, seg.options.timestamp.unwrap().0))
            } else {
                None
            },
            ..Default::default()
        };
        let mut flags = TCP_SYN | TCP_ACK;
        if self.config.enable_ecn && (seg.flags & (TCP_ECE | 0x80)) == (TCP_ECE | 0x80) {
            flags |= TCP_ECE;
        }
        let total_len = tcp_packet_len(seg.dst_ip.version, &opts, 0);
        let mut nic_flags = 0u16;
        if self.config.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if !(seg.dst_ip.is_loopback() && seg.src_ip.is_loopback()) {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let params = TcpTxParams {
            src_ip: &seg.dst_ip,
            dst_ip: &seg.src_ip,
            src_port: seg.dst_port,
            dst_port: seg.src_port,
            seq: cookie_isn,
            ack: seg.seq.wrapping_add(1),
            flags,
            window: l_rcvbuf.min(u16::MAX as u32) as u16,
            ipv4_id: 0,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: self.config.checksum,
        };
        sink.emit_in_place(frame_meta, total_len, |dst| {
            write_ip_tcp_into(dst, &params, &[]);
        });
    }

    // ========================================================================
    // Flush, Timers, ICMP Errors, ProcFS, Snapshots, Clone Reset, M8 Upgrades
    // ========================================================================

    pub fn flush_all_pending_tx(&self, now_us: u64, sink: &mut impl TxFrameSink) -> usize {
        let mut total = 0;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            let mut shard = self.lock_shard(i);
            total += shard.flush_pending_tx(now_us, sink);
            if shard.live_count() == 0 {
                self.shard_active[i].store(false, Ordering::Release);
            }
        }
        total
    }

    pub fn poll_all_timers(
        &self,
        now_us: u64,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> usize {
        let mut total = 0;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::Acquire) {
                continue;
            }
            let mut shard = self.lock_shard(i);
            total += shard.poll_timers(now_us, sink, actions);
            if shard.live_count() == 0 {
                self.shard_active[i].store(false, Ordering::Release);
            }
        }
        total
    }

    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        for i in 0..self.shards.len() {
            if !self.shard_active[i].load(Ordering::SeqCst) {
                continue;
            }
            if let Some(d) = self.lock_shard(i).next_timer_deadline_us() {
                best = Some(match best {
                    Some(prev) => prev.min(d),
                    None => d,
                });
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_packet_too_big(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        next_hop_mtu: u32,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> bool {
        let idx = self.shard_for_tuple(local_ip, local_port, remote_ip, remote_port);
        self.lock_shard(idx).on_icmp_packet_too_big(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            next_hop_mtu,
            now_us,
            sink,
        )
    }

    pub fn on_icmp_unreachable(
        &self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        actions: &mut DeferredActions,
    ) -> bool {
        let idx = self.shard_for_tuple(local_ip, local_port, remote_ip, remote_port);
        self.lock_shard(idx).on_icmp_unreachable(
            local_ip,
            local_port,
            remote_ip,
            remote_port,
            errno,
            actions,
        )
    }

    pub fn collect_proc_entries(&self) -> Vec<TcpProcEntry> {
        let mut out = Vec::new();
        {
            let ctrl = self.control.read().unwrap();
            for s in ctrl.sockets.values() {
                if s.listening && !s.shutdown_rd {
                    let ip = s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
                        IpAddrBytes::UNSPEC_V4
                    } else {
                        IpAddrBytes::UNSPEC_V6
                    });
                    out.push(TcpProcEntry {
                        handle: ConnHandle::new(0, s.id, 1),
                        inode: s.inode,
                        ip_version: ip.version,
                        local_ip: ip,
                        local_port: s.bound_port,
                        remote_ip: if ip.version == 4 {
                            IpAddrBytes::UNSPEC_V4
                        } else {
                            IpAddrBytes::UNSPEC_V6
                        },
                        remote_port: 0,
                        state: TcpState::Listen,
                        tx_queue: 0,
                        rx_queue: s.accept_queue.len() as u32,
                        retransmits: 0,
                        rto_us: 0,
                    });
                }
            }
        }
        for i in 0..self.shards.len() {
            self.lock_shard(i).collect_proc_entries(&mut out);
        }
        out
    }

    /// Snapshot entire TCP engine (control sockets + all shard full columns + zero-copy CoW extents),
    /// recording the latest observed monotonic clock across shards as `clock_base_us`.
    pub fn snapshot_full(&self) -> TcpEngineSnapshot {
        self.snapshot_full_inner(None)
    }

    /// Snapshot entire TCP engine at explicit source monotonic clock `now_us` (microseconds).
    pub fn snapshot_full_at(&self, now_us: u64) -> TcpEngineSnapshot {
        self.snapshot_full_inner(Some(now_us))
    }

    fn snapshot_full_inner(&self, explicit_now_us: Option<u64>) -> TcpEngineSnapshot {
        let ctrl = self.control.read().unwrap();
        let mut control_sockets: Vec<ControlSocketState> = ctrl.sockets.values().cloned().collect();
        control_sockets.sort_by_key(|s| s.id);
        let next_control_id = ctrl.next_id;
        let ephemeral_cursor = ctrl.ephemeral_cursor;
        let port_range = ctrl.port_range;
        drop(ctrl);

        let mut shards = Vec::with_capacity(self.shards.len());
        let mut schema_version = NetSchemaVersion::V1;
        let mut v3_activated = false;
        let mut max_observed_us: Option<u64> = explicit_now_us;
        for i in 0..self.shards.len() {
            let mut s = self.lock_shard(i);
            schema_version = s.schema_version;
            v3_activated = s.v3_activated;
            let mut ss = s.snapshot_full();
            if let Some(obs) = ss.clock_base_us {
                max_observed_us = Some(max_observed_us.map_or(obs, |prev| prev.max(obs)));
            }
            if let Some(now) = explicit_now_us {
                ss.clock_base_us = Some(ss.clock_base_us.map_or(now, |obs| obs.max(now)));
            }
            shards.push(ss);
        }

        TcpEngineSnapshot {
            num_shards: self.shards.len(),
            schema_version,
            v3_activated,
            sandbox_epoch: self.sandbox_epoch.load(Ordering::Acquire),
            clock_base_us: max_observed_us,
            next_control_id,
            ephemeral_cursor,
            port_range,
            control_sockets,
            shards,
        }
    }

    /// Reconstruct a [`TcpEngine`] from a [`TcpEngineSnapshot`] (same-host clock base).
    pub fn restore_from_snapshot(
        snap: &TcpEngineSnapshot,
        config: TcpConfig,
    ) -> Result<Self, SnapshotError> {
        Self::restore_from_snapshot_at(snap, config, None)
    }

    /// Reconstruct a [`TcpEngine`] from a [`TcpEngineSnapshot`], rebasing RFC 7323 TSval
    /// offsets, RACK/CUBIC timestamps, and active timer deadlines onto `dst_now_us` when both
    /// `snap.clock_base_us` (or per-shard `clock_base_us`) and `dst_now_us` are present.
    pub fn restore_from_snapshot_at(
        snap: &TcpEngineSnapshot,
        config: TcpConfig,
        dst_now_us: Option<u64>,
    ) -> Result<Self, SnapshotError> {
        if !snap.num_shards.is_power_of_two() || snap.shards.len() != snap.num_shards {
            return Err(SnapshotError::InvalidData(
                "invalid shard count in snapshot",
            ));
        }
        let timer_armed = std::sync::Arc::new(AtomicU64::new(u64::MAX));
        let mut shards = Vec::with_capacity(snap.num_shards);
        let mut shard_active = Vec::with_capacity(snap.num_shards);
        for ss in &snap.shards {
            let mut shard =
                TcpShard::restore_from_snapshot_at(ss, config, snap.clock_base_us, dst_now_us)?;
            let shard_earliest = shard.timer_armed.load(Ordering::Acquire);
            if shard_earliest < u64::MAX {
                timer_armed.fetch_min(shard_earliest, Ordering::SeqCst);
            }
            shard.timer_armed = std::sync::Arc::clone(&timer_armed);
            let active = shard.live_count() > 0;
            shards.push(CacheAligned::new(Mutex::new(shard)));
            shard_active.push(AtomicBool::new(active));
        }

        let mut ctrl = ControlTable::new(snap.port_range);
        ctrl.next_id = snap.next_control_id;
        ctrl.ephemeral_cursor = snap.ephemeral_cursor;
        for s in &snap.control_sockets {
            if s.bound_port != 0
                && let Some(ip) = s.bound_ip
            {
                ctrl.bound_ports
                    .entry((ip.version, ip.bytes, s.bound_port))
                    .or_default()
                    .push(s.id);
            }
            ctrl.sockets.insert(s.id, s.clone());
        }

        Ok(Self {
            shards,
            shard_active,
            shard_mask: snap.num_shards - 1,
            control: RwLock::new(ctrl),
            config,
            syn_cookie_secret: SynCookieSecret::default(),
            sandbox_epoch: AtomicU64::new(snap.sandbox_epoch),
            passive_attempts: AtomicU64::new(0),
            passive_failed_attempts: AtomicU64::new(0),
            listen_drops: AtomicU64::new(0),
            syn_cookies_sent: AtomicU64::new(0),
            syn_cookies_accepted: AtomicU64::new(0),
            syn_cookies_rejected: AtomicU64::new(0),
            somaxconn: AtomicU32::new(4096),
            timer_armed,
        })
    }

    /// Hazard B:F5.4 clone reset: bumps `sandbox_epoch`, eagerly resets every inherited
    /// non-listening TCP connection with `ECONNRESET` + `EPOLLERR | EPOLLHUP` wakes,
    /// while preserving all listening sockets intact!
    pub fn on_clone(&self, new_epoch: SandboxEpoch) -> (usize, DeferredActions) {
        self.sandbox_epoch.store(new_epoch.raw(), Ordering::Release);
        let mut actions = DeferredActions::new();
        let mut reset_total = 0usize;

        for i in 0..self.shards.len() {
            reset_total += self
                .lock_shard(i)
                .reset_inherited_for_clone(new_epoch, &mut actions);
        }

        // Preserve listening sockets, clear any half-open/queued inherited child connections,
        // update their sandbox_epoch to `new_epoch`, and ALSO emit wakes for promoted
        // `Control(id)` handles whose underlying `ConnHandle` was reset (Hazard B:F5.4:
        // tasks that registered a non-blocking socket in epoll before `connect()`).
        let mut ctrl = self.control.write().unwrap();
        for s in ctrl.sockets.values_mut() {
            if s.listening {
                s.accept_queue.clear();
                s.syn_children.clear();
                s.sandbox_epoch = new_epoch.raw();
            } else if let Some(h) = s.promoted
                && actions.wakes.iter().any(|w| w.token == h.wait_token())
            {
                actions.push_wake(
                    TcpSocketId::Control(s.id).wait_token(),
                    Readiness::ERR | Readiness::HUP | Readiness::IN | Readiness::OUT,
                );
            }
        }
        (reset_total, actions)
    }

    /// M8 Step 1 (`V1 -> V2`): O(1) zero-default column upgrade across all shards.
    pub fn upgrade_v1_to_v2(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).upgrade_v1_to_v2()?;
        }
        Ok(())
    }

    /// M8 Step 2 (`V2 -> V3`): Add-then-switch 64-bit ns RTT column migration across all shards.
    pub fn upgrade_v2_to_v3(&self) -> Result<usize, Errno> {
        let mut migrated = 0;
        for i in 0..self.shards.len() {
            migrated += self.lock_shard(i).upgrade_v2_to_v3()?;
        }
        Ok(migrated)
    }

    pub fn activate_v3(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).activate_v3()?;
        }
        Ok(())
    }

    /// M8 Pre-activation canary rollback (`V3 -> V2`).
    pub fn rollback_v3_to_v2(&self) -> Result<(), Errno> {
        for i in 0..self.shards.len() {
            self.lock_shard(i).rollback_v3_to_v2()?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> (NetSchemaVersion, bool) {
        let s = self.lock_shard(0);
        (s.schema_version, s.v3_activated)
    }

    pub fn total_live_connections(&self) -> usize {
        (0..self.shards.len())
            .map(|i| self.lock_shard(i).live_count())
            .sum()
    }

    /// Segments dropped by the RFC 7323 PAWS check since this engine was created.
    pub fn paws_drops(&self) -> u64 {
        (0..self.shards.len())
            .map(|i| self.lock_shard(i).paws_drops)
            .sum()
    }

    /// RFC 5961 challenge ACKs emitted across all shards since this engine was created.
    pub fn challenge_acks_sent(&self) -> u64 {
        (0..self.shards.len())
            .map(|i| self.lock_shard(i).challenge_acks_sent)
            .sum()
    }

    /// RFC 5961 §7 challenge ACKs suppressed by the per-second rate limiter across all shards.
    pub fn challenge_acks_suppressed(&self) -> u64 {
        (0..self.shards.len())
            .map(|i| self.lock_shard(i).challenge_acks_suppressed)
            .sum()
    }

    /// Loss-recovery counters of every connection since this engine was created.
    pub fn recovery_stats(&self) -> RecoveryStats {
        let mut total = RecoveryStats::default();
        for i in 0..self.shards.len() {
            total += self.lock_shard(i).recovery;
        }
        total
    }

    /// Starts (or stops and clears) the per-connection [`LossEvent`] trace. Off by default.
    pub fn set_loss_trace(&self, on: bool) {
        for i in 0..self.shards.len() {
            self.lock_shard(i).set_loss_trace(on);
        }
    }

    /// Takes the trace recorded so far, in time order.
    pub fn take_loss_trace(&self) -> Vec<LossEvent> {
        let mut all: Vec<LossEvent> = (0..self.shards.len())
            .flat_map(|i| self.lock_shard(i).take_loss_trace())
            .collect();
        all.sort_by_key(|e| e.at_us);
        all
    }
}

// ============================================================================
// SockoptTarget Adapters for `crate::sockopt::setsockopt` / `getsockopt`
// ============================================================================

struct ControlSockoptAdapter<'a> {
    state: &'a mut ControlSocketState,
}

impl SockoptTarget for ControlSockoptAdapter<'_> {
    fn domain(&self) -> i32 {
        self.state.domain as i32
    }
    fn sock_type(&self) -> i32 {
        SOCK_STREAM
    }
    fn protocol(&self) -> i32 {
        IPPROTO_TCP
    }
    fn is_listening(&self) -> bool {
        self.state.listening && !self.state.shutdown_rd
    }
    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }
    fn options(&self) -> &SocketOptions {
        &self.state.sockopts
    }
    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.state.sockopts
    }
    fn supports_tcp_opts(&self) -> bool {
        true
    }
    fn supports_ip_opts(&self) -> bool {
        true
    }
    fn supports_ipv6_opts(&self) -> bool {
        self.state.domain == AF_INET6 as u8
    }
    fn tcp_info(&self) -> Option<TcpInfo> {
        Some(TcpInfo {
            tcpi_state: if self.state.listening && !self.state.shutdown_rd {
                10 // TCP_LISTEN
            } else {
                7 // TCP_CLOSE
            },
            ..TcpInfo::default()
        })
    }
}

struct ConnSockoptAdapter {
    domain: i32,
    opts: SocketOptions,
    info: Option<TcpInfo>,
    sndbuf_changed: bool,
    rcvbuf_changed: bool,
}

impl ConnSockoptAdapter {
    fn from_rows(
        tuple: &ConnTupleRow,
        row: &TcpOptsRow,
        meta: &BufMetaRow,
        extra: &TcpConnExtraOpts,
        info: Option<TcpInfo>,
    ) -> Self {
        let mut opts = SocketOptions {
            sndbuf: meta.tx_cap,
            rcvbuf: meta.rx_cap,
            sndbuf_locked: (row.opt_flags & OPT_FLAG_SNDBUF_LOCK) != 0,
            rcvbuf_locked: (row.opt_flags & OPT_FLAG_RCVBUF_LOCK) != 0,
            tcp_nodelay: (row.opt_flags & OPT_FLAG_NODELAY) != 0,
            tcp_cork: (row.opt_flags & OPT_FLAG_CORK) != 0,
            keepalive: (row.opt_flags & OPT_FLAG_KEEPALIVE) != 0,
            reuse_addr: (row.opt_flags & OPT_FLAG_REUSEADDR) != 0,
            reuse_port: (row.opt_flags & OPT_FLAG_REUSEPORT) != 0,
            ipv6_v6only: (row.opt_flags & OPT_FLAG_V6ONLY) != 0,
            tcp_keepidle: row.keepidle_secs as i32,
            tcp_keepintvl: row.keepintvl_secs as i32,
            tcp_keepcnt: row.keepcnt as i32,
            tcp_user_timeout: row.user_timeout_ms,
            ip_ttl: tuple.ttl as i32,
            ipv6_unicast_hops: tuple.ttl as i32,
            ..SocketOptions::default()
        };
        extra.apply_to(&mut opts);
        opts.linger.onoff = (row.opt_flags & OPT_FLAG_LINGER_ON) != 0;
        opts.linger.linger_secs = row.linger_secs as i32;
        if row.maxseg_override > 0 {
            opts.tcp_maxseg = row.maxseg_override as i32;
        }
        Self {
            domain: tuple.domain as i32,
            opts,
            info,
            sndbuf_changed: false,
            rcvbuf_changed: false,
        }
    }

    fn to_opts_row(&self, mut prev: TcpOptsRow) -> TcpOptsRow {
        let set_bit = |flags: &mut u16, bit: u16, on: bool| {
            if on {
                *flags |= bit;
            } else {
                *flags &= !bit;
            }
        };
        set_bit(&mut prev.opt_flags, OPT_FLAG_NODELAY, self.opts.tcp_nodelay);
        set_bit(&mut prev.opt_flags, OPT_FLAG_CORK, self.opts.tcp_cork);
        set_bit(&mut prev.opt_flags, OPT_FLAG_KEEPALIVE, self.opts.keepalive);
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_REUSEADDR,
            self.opts.reuse_addr,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_REUSEPORT,
            self.opts.reuse_port,
        );
        set_bit(&mut prev.opt_flags, OPT_FLAG_V6ONLY, self.opts.ipv6_v6only);
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_SNDBUF_LOCK,
            self.opts.sndbuf_locked,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_RCVBUF_LOCK,
            self.opts.rcvbuf_locked,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_LINGER_ON,
            self.opts.linger.onoff,
        );
        prev.linger_secs = self.opts.linger.linger_secs.clamp(0, 65535) as u16;
        prev.keepidle_secs = self.opts.tcp_keepidle.clamp(1, 65535) as u16;
        prev.keepintvl_secs = self.opts.tcp_keepintvl.clamp(1, 65535) as u16;
        prev.keepcnt = self.opts.tcp_keepcnt.clamp(1, 127) as u8;
        prev.user_timeout_ms = self.opts.tcp_user_timeout;
        if self.opts.tcp_maxseg != sockopt::DEFAULT_TCP_MAXSEG {
            prev.maxseg_override = self.opts.tcp_maxseg.clamp(88, 65535) as u16;
        }
        prev
    }
}

impl SockoptTarget for ConnSockoptAdapter {
    fn domain(&self) -> i32 {
        self.domain
    }
    fn sock_type(&self) -> i32 {
        SOCK_STREAM
    }
    fn protocol(&self) -> i32 {
        IPPROTO_TCP
    }
    fn is_listening(&self) -> bool {
        false
    }
    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }
    fn options(&self) -> &SocketOptions {
        &self.opts
    }
    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.opts
    }
    fn supports_tcp_opts(&self) -> bool {
        true
    }
    fn supports_ip_opts(&self) -> bool {
        true
    }
    fn supports_ipv6_opts(&self) -> bool {
        self.domain == AF_INET6 as i32
    }
    fn tcp_info(&self) -> Option<TcpInfo> {
        self.info
    }
    fn on_set_sndbuf(&mut self, _size: u32) {
        self.sndbuf_changed = true;
    }
    fn on_set_rcvbuf(&mut self, _size: u32) {
        self.rcvbuf_changed = true;
    }
}
