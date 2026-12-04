//! One-file-per-item Linux socket option registry and build-time dispatch table (Repo Rule 6).
//!
//! Adding a new `.rs` file in `src/sockopt/` exporting `LEVEL`, `OPTNAME`, `NAME`,
//! `get`, and `set` automatically registers it via `build.rs` without editing any
//! shared registration list. Claiming an already-registered `(LEVEL, OPTNAME)` pair
//! fails compilation.

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_UNIX, PeerCredentials, SOL_SOCKET, net_errno};

// Linux default/min/max socket buffer limits.
pub const DEFAULT_SO_BUF: u32 = 212_992;
pub const MIN_SO_RCVBUF: u32 = 2_304;
pub const MIN_SO_SNDBUF: u32 = 4_608;
pub const MAX_SO_BUF: u32 = 16 * 1024 * 1024;

// Default TCP / IP / IPv6 option values matching Linux defaults.
pub const DEFAULT_TCP_KEEPIDLE: i32 = 7200;
pub const DEFAULT_TCP_KEEPINTVL: i32 = 75;
pub const DEFAULT_TCP_KEEPCNT: i32 = 9;
pub const DEFAULT_TCP_MAXSEG: i32 = 536;
pub const DEFAULT_IP_TTL: i32 = 64;
pub const DEFAULT_IPV6_UNICAST_HOPS: i32 = 64;
pub const DEFAULT_IPV6_MULTICAST_HOPS: i32 = 1;

/// Linux `EDOM` (`33`) returned when `SO_RCVTIMEO`/`SO_SNDTIMEO` `tv_usec` is out of range.
pub const EDOM: Errno = Errno(33);

/// Linux `struct linger` (8 bytes LE).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Linger {
    pub onoff: bool,
    pub linger_secs: i32,
}

/// Linux 64-bit `struct timeval` (16 bytes LE).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SocketTimeout {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

/// Linux `struct tcp_info` wire layout (104 bytes LE, `include/uapi/linux/tcp.h`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TcpInfo {
    pub tcpi_state: u8,
    pub tcpi_ca_state: u8,
    pub tcpi_retransmits: u8,
    pub tcpi_probes: u8,
    pub tcpi_backoff: u8,
    pub tcpi_options: u8,
    /// Low 4 bits: `snd_wscale`, high 4 bits: `rcv_wscale`.
    pub tcpi_wscale: u8,
    pub tcpi_delivery_rate_app_limited: u8,
    pub tcpi_rto: u32,
    pub tcpi_ato: u32,
    pub tcpi_snd_mss: u32,
    pub tcpi_rcv_mss: u32,
    pub tcpi_unacked: u32,
    pub tcpi_sacked: u32,
    pub tcpi_lost: u32,
    pub tcpi_retrans: u32,
    pub tcpi_fackets: u32,
    pub tcpi_last_data_sent: u32,
    pub tcpi_last_ack_sent: u32,
    pub tcpi_last_data_recv: u32,
    pub tcpi_last_ack_recv: u32,
    pub tcpi_pmtu: u32,
    pub tcpi_rcv_ssthresh: u32,
    pub tcpi_rtt: u32,
    pub tcpi_rttvar: u32,
    pub tcpi_snd_ssthresh: u32,
    pub tcpi_snd_cwnd: u32,
    pub tcpi_advmss: u32,
    pub tcpi_reordering: u32,
    pub tcpi_rcv_rtt: u32,
    pub tcpi_rcv_space: u32,
    pub tcpi_total_retrans: u32,
}

impl TcpInfo {
    pub const WIRE_LEN: usize = 104;

    pub fn to_le_bytes(self) -> [u8; Self::WIRE_LEN] {
        let mut b = [0u8; Self::WIRE_LEN];
        b[0] = self.tcpi_state;
        b[1] = self.tcpi_ca_state;
        b[2] = self.tcpi_retransmits;
        b[3] = self.tcpi_probes;
        b[4] = self.tcpi_backoff;
        b[5] = self.tcpi_options;
        b[6] = self.tcpi_wscale;
        b[7] = self.tcpi_delivery_rate_app_limited;
        let words: [u32; 24] = [
            self.tcpi_rto,
            self.tcpi_ato,
            self.tcpi_snd_mss,
            self.tcpi_rcv_mss,
            self.tcpi_unacked,
            self.tcpi_sacked,
            self.tcpi_lost,
            self.tcpi_retrans,
            self.tcpi_fackets,
            self.tcpi_last_data_sent,
            self.tcpi_last_ack_sent,
            self.tcpi_last_data_recv,
            self.tcpi_last_ack_recv,
            self.tcpi_pmtu,
            self.tcpi_rcv_ssthresh,
            self.tcpi_rtt,
            self.tcpi_rttvar,
            self.tcpi_snd_ssthresh,
            self.tcpi_snd_cwnd,
            self.tcpi_advmss,
            self.tcpi_reordering,
            self.tcpi_rcv_rtt,
            self.tcpi_rcv_space,
            self.tcpi_total_retrans,
        ];
        for (i, w) in words.iter().enumerate() {
            let off = 8 + i * 4;
            b[off..off + 4].copy_from_slice(&w.to_le_bytes());
        }
        b
    }
}

/// Plain-data socket options state shared across Unix, Netlink, and future TCP/UDP sockets.
///
/// Holds zero back-pointers or callbacks, keeping it trivially snapshottable.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SocketOptions {
    pub reuse_addr: bool,
    pub reuse_port: bool,
    pub broadcast: bool,
    pub keepalive: bool,
    pub passcred: bool,
    pub has_bpf_filter: bool,
    pub no_check: bool,
    pub timestamp: bool,
    pub sndbuf: u32,
    pub rcvbuf: u32,
    /// Set by `SO_SNDBUF` / `SO_RCVBUF` (Linux `SOCK_SNDBUF_LOCK` / `SOCK_RCVBUF_LOCK`).
    pub sndbuf_locked: bool,
    pub rcvbuf_locked: bool,
    pub linger: Linger,
    pub rcvtimeo: SocketTimeout,
    pub sndtimeo: SocketTimeout,
    pub rcvlowat: i32,
    pub last_error: i32,
    // TCP options
    pub tcp_nodelay: bool,
    pub tcp_cork: bool,
    pub tcp_keepidle: i32,
    pub tcp_keepintvl: i32,
    pub tcp_keepcnt: i32,
    pub tcp_maxseg: i32,
    pub tcp_user_timeout: u32,
    pub tcp_syncnt: u8,
    pub tcp_defer_accept: u32,
    pub tcp_window_clamp: u32,
    pub tcp_inq: bool,
    // IP / IPv6 options
    pub ip_ttl: i32,
    pub ip_recverr: bool,
    pub ip_tos: u8,
    pub ip_pktinfo: bool,
    pub ip_recvttl: bool,
    pub ip_recvtos: bool,
    pub ip_multicast_ttl: u8,
    pub ip_multicast_loop: bool,
    pub ip_multicast_if: [u8; 4],
    pub ip_multicast_ifindex: i32,
    pub ip_recvorigdstaddr: bool,
    pub ip_mtu_discover: i32,
    pub ipv6_v6only: bool,
    pub ipv6_unicast_hops: i32,
    pub ipv6_multicast_if: i32,
    pub ipv6_multicast_hops: i32,
    pub ipv6_multicast_loop: bool,
    pub ipv6_recverr: bool,
    pub ipv6_tclass: u8,
    pub ipv6_recvtclass: bool,
    pub ipv6_recvhoplimit: bool,
    pub ipv6_recvpktinfo: bool,
    pub ipv6_recvorigdstaddr: bool,
}

impl Default for SocketOptions {
    fn default() -> Self {
        Self {
            reuse_addr: false,
            reuse_port: false,
            broadcast: false,
            keepalive: false,
            passcred: false,
            has_bpf_filter: false,
            no_check: false,
            timestamp: false,
            sndbuf: DEFAULT_SO_BUF,
            rcvbuf: DEFAULT_SO_BUF,
            sndbuf_locked: false,
            rcvbuf_locked: false,
            linger: Linger::default(),
            rcvtimeo: SocketTimeout::default(),
            sndtimeo: SocketTimeout::default(),
            rcvlowat: 1,
            last_error: 0,
            tcp_nodelay: false,
            tcp_cork: false,
            tcp_keepidle: DEFAULT_TCP_KEEPIDLE,
            tcp_keepintvl: DEFAULT_TCP_KEEPINTVL,
            tcp_keepcnt: DEFAULT_TCP_KEEPCNT,
            tcp_maxseg: DEFAULT_TCP_MAXSEG,
            tcp_user_timeout: 0,
            tcp_syncnt: 6,
            tcp_defer_accept: 0,
            tcp_window_clamp: 0,
            tcp_inq: false,
            ip_ttl: DEFAULT_IP_TTL,
            ip_recverr: false,
            ip_tos: 0,
            ip_pktinfo: false,
            ip_recvttl: false,
            ip_recvtos: false,
            ip_multicast_ttl: 1,
            ip_multicast_loop: true,
            ip_multicast_if: [0; 4],
            ip_multicast_ifindex: 0,
            ip_recvorigdstaddr: false,
            ip_mtu_discover: 1, // IP_PMTUDISC_WANT
            ipv6_v6only: false,
            ipv6_unicast_hops: DEFAULT_IPV6_UNICAST_HOPS,
            ipv6_multicast_if: 0,
            ipv6_multicast_hops: DEFAULT_IPV6_MULTICAST_HOPS,
            ipv6_multicast_loop: true,
            ipv6_recverr: false,
            ipv6_tclass: 0,
            ipv6_recvtclass: false,
            ipv6_recvhoplimit: false,
            ipv6_recvpktinfo: false,
            ipv6_recvorigdstaddr: false,
        }
    }
}

/// Target interface implemented by every socket type for `getsockopt` / `setsockopt`.
pub trait SockoptTarget {
    fn domain(&self) -> i32;
    fn sock_type(&self) -> i32;
    fn protocol(&self) -> i32;
    fn is_listening(&self) -> bool;
    fn peer_credentials(&self) -> Option<PeerCredentials>;
    fn options(&self) -> &SocketOptions;
    fn options_mut(&mut self) -> &mut SocketOptions;

    fn supports_tcp_opts(&self) -> bool {
        false
    }

    fn supports_ip_opts(&self) -> bool {
        false
    }

    fn supports_ipv6_opts(&self) -> bool {
        false
    }

    fn tcp_info(&self) -> Option<TcpInfo> {
        None
    }

    fn on_set_sndbuf(&mut self, _size: u32) {}
    fn on_set_rcvbuf(&mut self, _size: u32) {}

    fn netlink_groups(&self) -> u32 {
        0
    }

    fn set_netlink_group(&mut self, _group: i32, _add: bool) {}

    fn add_ip_membership(
        &mut self,
        _group: [u8; 4],
        _iface: [u8; 4],
        _ifindex: i32,
    ) -> Result<(), Errno> {
        Err(net_errno::EOPNOTSUPP)
    }

    fn drop_ip_membership(
        &mut self,
        _group: [u8; 4],
        _iface: [u8; 4],
        _ifindex: i32,
    ) -> Result<(), Errno> {
        Err(net_errno::EOPNOTSUPP)
    }

    fn set_ipv6_multicast_if(&mut self, ifindex: i32) -> Result<(), Errno> {
        if ifindex < 0 || (ifindex > 0 && ifindex != 1 && ifindex != 2) {
            return Err(Errno::ENODEV);
        }
        self.options_mut().ipv6_multicast_if = ifindex;
        Ok(())
    }

    fn add_ipv6_membership(&mut self, _group: [u8; 16], _ifindex: u32) -> Result<(), Errno> {
        Err(net_errno::EOPNOTSUPP)
    }

    fn drop_ipv6_membership(&mut self, _group: [u8; 16], _ifindex: u32) -> Result<(), Errno> {
        Err(net_errno::EOPNOTSUPP)
    }
}

pub type SockoptGetFn = fn(&mut dyn SockoptTarget, &mut [u8]) -> Result<usize, Errno>;
pub type SockoptSetFn = fn(&mut dyn SockoptTarget, &[u8]) -> Result<(), Errno>;

/// Single entry in the build-time generated socket option registry.
#[derive(Copy, Clone)]
pub struct SockoptEntry {
    pub level: i32,
    pub optname: i32,
    pub name: &'static str,
    pub get: SockoptGetFn,
    pub set: SockoptSetFn,
}

impl core::fmt::Debug for SockoptEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SockoptEntry")
            .field("level", &self.level)
            .field("optname", &self.optname)
            .field("name", &self.name)
            .finish()
    }
}

/// Build-time generated module list, duplicate check, and `match (level, optname)` dispatch.
pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/sockopt_generated.rs"));
}

/// All registered socket options in deterministic filename order.
pub const REGISTERED_SOCKOPTS: &[SockoptEntry] = generated::REGISTERED_SOCKOPTS;

/// Dispatch `getsockopt(level, optname)` through the build-time generated table.
pub fn getsockopt(
    target: &mut dyn SockoptTarget,
    level: i32,
    optname: i32,
    out: &mut [u8],
) -> Result<usize, Errno> {
    if level != SOL_SOCKET && target.domain() == i32::from(AF_UNIX) {
        return Err(net_errno::EOPNOTSUPP);
    }
    generated::dispatch_get(target, level, optname, out)
}

/// Dispatch `setsockopt(level, optname)` through the build-time generated table.
pub fn setsockopt(
    target: &mut dyn SockoptTarget,
    level: i32,
    optname: i32,
    val: &[u8],
) -> Result<(), Errno> {
    if level != SOL_SOCKET && target.domain() == i32::from(AF_UNIX) {
        return Err(net_errno::EOPNOTSUPP);
    }
    generated::dispatch_set(target, level, optname, val)
}

/// Look up a registered socket option's metadata by `(level, optname)`.
pub fn lookup_sockopt(level: i32, optname: i32) -> Option<SockoptEntry> {
    REGISTERED_SOCKOPTS
        .iter()
        .copied()
        .find(|e| e.level == level && e.optname == optname)
}

// Shared wire-encoding helpers used by per-option files in `src/sockopt/`.

pub(crate) fn read_i32(val: &[u8]) -> Result<i32, Errno> {
    if val.len() < 4 {
        return Err(Errno::EINVAL);
    }
    Ok(i32::from_ne_bytes([val[0], val[1], val[2], val[3]]))
}

pub(crate) fn write_i32(out: &mut [u8], value: i32) -> Result<usize, Errno> {
    if out.len() < 4 {
        return Err(Errno::EINVAL);
    }
    out[0..4].copy_from_slice(&value.to_ne_bytes());
    Ok(4)
}

pub(crate) fn read_bool_i32(val: &[u8]) -> Result<bool, Errno> {
    Ok(read_i32(val)? != 0)
}

pub(crate) fn write_bool_i32(out: &mut [u8], value: bool) -> Result<usize, Errno> {
    write_i32(out, i32::from(value))
}

pub(crate) fn read_only_err() -> Result<(), Errno> {
    Err(net_errno::ENOPROTOOPT)
}
