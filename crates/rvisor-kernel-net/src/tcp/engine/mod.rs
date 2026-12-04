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

mod ingress;
mod lifecycle;
mod socket_ops;
mod sockopt;

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_INET, AF_INET6, DeferredActions, IPPROTO_TCP, PeerCredentials, Readiness, SOCK_STREAM,
    SandboxEpoch, SnapshotError, WaitToken,
};
use crate::sockopt::{SocketOptions, SocketTimeout, SockoptTarget, TcpInfo};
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
            maxseg_override: if self.sockopts.tcp_maxseg != crate::sockopt::DEFAULT_TCP_MAXSEG {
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
        Err(Errno::EADDRNOTAVAIL)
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
