//! Columnar plain-data UDP socket table supporting IPv4, IPv6, RFC 3493 dual-stack
//! (`IPV6_V6ONLY` on/off), `SO_REUSEADDR`/`SO_REUSEPORT`, ephemeral port allocation,
//! ICMP error delivery to connected sockets, and deterministic snapshots.

use std::collections::VecDeque;
use std::net::Ipv4Addr;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_INET, AF_INET6, AF_UNSPEC, DeferredActions, IPPROTO_UDP, MsgFlags, PeerCredentials,
    Readiness, SOCK_DGRAM, SnapshotError, WaitToken, net_errno,
};
use crate::buf::{ColumnStore, DirtyColumnPages};
use crate::sockopt::{self, SocketOptions, SockoptTarget};
use crate::tcp::SocketAddr;
use crate::wire::ip::{IpAddrBytes, flow_hash_from_tuple};
use crate::wire::nic::{
    ChecksumMode, NIC_FLAG_EGRESS, NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};
use crate::wire::udp::{ParsedUdpDatagram, udp_packet_len, write_ip_udp_with_tos_into};

/// Maximum queued incoming datagrams per UDP socket before tail-drop.
pub const MAX_UDP_RX_QUEUE_PACKETS: usize = 256;
/// Default maximum queued bytes per UDP socket (`SO_RCVBUF`).
pub const DEFAULT_UDP_RCVBUF: u32 = 212_992;

/// Generational handle to a UDP socket row.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct UdpSocketId {
    pub index: u32,
    pub generation: u32,
}

impl UdpSocketId {
    #[inline]
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.generation & 1) == 1
    }

    /// Derive a globally unique [`WaitToken`] (domain tag `0x55` = `'U'` in high byte).
    #[inline]
    pub const fn wait_token(self) -> WaitToken {
        WaitToken(
            (0x55u64 << 56)
                | (((self.generation as u64) & 0x00ff_ffff) << 32)
                | (self.index as u64),
        )
    }
}

// UDP row flag bits.
pub const UDP_FLAG_BOUND: u16 = 1 << 0;
pub const UDP_FLAG_CONNECTED: u16 = 1 << 1;
pub const UDP_FLAG_V6ONLY: u16 = 1 << 2;
pub const UDP_FLAG_REUSEADDR: u16 = 1 << 3;
pub const UDP_FLAG_REUSEPORT: u16 = 1 << 4;
pub const UDP_FLAG_BROADCAST: u16 = 1 << 5;
/// Socket was implicitly bound by `connect()` (not explicit `bind()`); `AF_UNSPEC` unbinds it.
pub const UDP_FLAG_IMPLICIT_BIND: u16 = 1 << 6;
/// Socket was explicitly bound to `0.0.0.0` or `::`; `AF_UNSPEC` resets `local_ip` to unspecified.
pub const UDP_FLAG_BOUND_UNSPEC: u16 = 1 << 7;

/// Fixed 64-byte plain-data UDP socket metadata column (never straddles 4 KiB pages).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UdpRow {
    pub domain: u8,
    pub local_ip_ver: u8,
    pub remote_ip_ver: u8,
    pub ttl: u8,
    pub flags: u16,
    pub local_port: u16,
    pub remote_port: u16,
    pub pmtu: u16,
    pub rcvbuf: u32,
    pub sndbuf: u32,
    pub last_error: i32,
    pub local_ip: [u8; 16],
    pub remote_ip: [u8; 16],
    pub rx_bytes: u32,
    pub _reserved: u32,
}

impl UdpRow {
    pub const SIZE: usize = 64;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.domain;
        dst[1] = self.local_ip_ver;
        dst[2] = self.remote_ip_ver;
        dst[3] = self.ttl;
        dst[4..6].copy_from_slice(&self.flags.to_le_bytes());
        dst[6..8].copy_from_slice(&self.local_port.to_le_bytes());
        dst[8..10].copy_from_slice(&self.remote_port.to_le_bytes());
        dst[10..12].copy_from_slice(&self.pmtu.to_le_bytes());
        dst[12..16].copy_from_slice(&self.rcvbuf.to_le_bytes());
        dst[16..20].copy_from_slice(&self.sndbuf.to_le_bytes());
        dst[20..24].copy_from_slice(&self.last_error.to_le_bytes());
        dst[24..40].copy_from_slice(&self.local_ip);
        dst[40..56].copy_from_slice(&self.remote_ip);
        dst[56..60].copy_from_slice(&self.rx_bytes.to_le_bytes());
        dst[60..64].copy_from_slice(&self._reserved.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        let mut local_ip = [0u8; 16];
        let mut remote_ip = [0u8; 16];
        local_ip.copy_from_slice(&src[24..40]);
        remote_ip.copy_from_slice(&src[40..56]);
        Self {
            domain: src[0],
            local_ip_ver: src[1],
            remote_ip_ver: src[2],
            ttl: src[3],
            flags: u16::from_le_bytes([src[4], src[5]]),
            local_port: u16::from_le_bytes([src[6], src[7]]),
            remote_port: u16::from_le_bytes([src[8], src[9]]),
            pmtu: u16::from_le_bytes([src[10], src[11]]),
            rcvbuf: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            sndbuf: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            last_error: i32::from_le_bytes(src[20..24].try_into().unwrap()),
            local_ip,
            remote_ip,
            rx_bytes: u32::from_le_bytes(src[56..60].try_into().unwrap()),
            _reserved: u32::from_le_bytes(src[60..64].try_into().unwrap()),
        }
    }

    #[inline]
    pub fn local_addr(&self) -> IpAddrBytes {
        IpAddrBytes {
            version: self.local_ip_ver,
            bytes: self.local_ip,
        }
    }

    #[inline]
    pub fn remote_addr(&self) -> IpAddrBytes {
        IpAddrBytes {
            version: self.remote_ip_ver,
            bytes: self.remote_ip,
        }
    }
}

/// Queued incoming UDP datagram.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UdpRxDatagram {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub ttl: u8,
    pub tos: u8,
    pub rx_timestamp_us: u64,
    pub payload: Vec<u8>,
}

/// Optional per-packet IP header overrides from `sendmsg(2)` control messages.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UdpSendOverrides {
    pub ip_ttl: Option<u8>,
    pub ip_tos: Option<u8>,
    pub ipv6_hoplimit: Option<u8>,
    pub ipv6_tclass: Option<u8>,
}

/// Metadata returned alongside a received UDP datagram for ancillary control messages.
#[derive(Copy, Clone, Debug)]
pub struct UdpRecvMeta {
    pub orig_dst: SocketAddr,
    /// Actual IP version of the received datagram (`4` or `6`).
    pub ip_ver: u8,
    pub ttl: u8,
    pub tos: u8,
    pub rx_timestamp_us: u64,
    pub opts: SocketOptions,
}

/// Outcome of delivering an incoming UDP datagram to [`UdpTable`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UdpDeliverOutcome {
    Delivered(UdpSocketId),
    /// No socket matched the destination address/port; caller should emit ICMP Port Unreachable.
    PortUnreachable,
    /// Matching socket's RX queue was full (tail-dropped silently).
    QueueFull,
}

/// Summary row for `/proc/net/udp` & `/proc/net/udp6`.
#[derive(Copy, Clone, Debug)]
pub struct UdpProcEntry {
    pub id: UdpSocketId,
    pub inode: u64,
    pub ip_version: u8,
    pub local_ip: IpAddrBytes,
    pub local_port: u16,
    pub remote_ip: IpAddrBytes,
    pub remote_port: u16,
    pub connected: bool,
    pub rx_queue: u32,
}

/// Snapshot of [`UdpTable`].
#[derive(Clone, Debug)]
pub struct UdpTableSnapshot {
    pub next_slot: u32,
    pub ephemeral_cursor: u16,
    pub port_range: (u16, u16),
    pub headers: DirtyColumnPages,
    pub rows: DirtyColumnPages,
    pub rx_queues: Vec<(u32, Vec<UdpRxDatagram>)>,
}

/// Maximum queued error entries per UDP socket (`IP_RECVERR` / `IPV6_RECVERR`).
const MAX_UDP_ERR_QUEUE: usize = 64;

/// Linux `MSG_ERRQUEUE` (`0x2000`) flag.
const MSG_ERRQUEUE_BIT: u32 = 0x2000;

/// Queued extended socket error (`IP_RECVERR` / `IPV6_RECVERR`) for `recvmsg(MSG_ERRQUEUE)`.
#[derive(Clone, Debug)]
pub struct UdpQueuedError {
    pub payload: Vec<u8>,
    pub dst: SocketAddr,
    pub offender: IpAddrBytes,
    pub ee_errno: u32,
    pub ee_origin: u8,
    pub ee_type: u8,
    pub ee_code: u8,
    pub ee_info: u32,
    pub ee_data: u32,
    /// IP version of the error cmsg (`4` -> `SOL_IP/IP_RECVERR`, `6` -> `SOL_IPV6/IPV6_RECVERR`).
    pub ip_ver: u8,
}

/// Columnar plain-data UDP socket table.
pub struct UdpTable {
    headers: ColumnStore<4>,
    rows: ColumnStore<{ UdpRow::SIZE }>,
    rx_queues: Vec<VecDeque<UdpRxDatagram>>,
    err_queues: Vec<VecDeque<UdpQueuedError>>,
    sockopts: Vec<SocketOptions>,
    mcast_groups: Vec<Vec<[u8; 4]>>,
    mcast_groups_v6: Vec<Vec<([u8; 16], u32)>>,
    inodes: Vec<u64>,
    bind_seq: Vec<u64>,
    last_rx_timestamp_us: Vec<Option<u64>>,
    next_bind_seq: u64,
    free_list: Vec<u32>,
    next_slot: u32,
    live_count: usize,
    ephemeral_cursor: u16,
    port_range: (u16, u16),
    ipv4_id: u16,
    checksum: ChecksumMode,
}

impl UdpTable {
    pub fn new(cap: usize, checksum: ChecksumMode) -> Self {
        let c = cap.max(64);
        Self {
            headers: ColumnStore::with_capacity(c),
            rows: ColumnStore::with_capacity(c),
            rx_queues: Vec::with_capacity(c),
            err_queues: Vec::with_capacity(c),
            sockopts: Vec::with_capacity(c),
            mcast_groups: Vec::with_capacity(c),
            mcast_groups_v6: Vec::with_capacity(c),
            inodes: Vec::with_capacity(c),
            bind_seq: Vec::with_capacity(c),
            last_rx_timestamp_us: Vec::with_capacity(c),
            next_bind_seq: 1,
            free_list: Vec::new(),
            next_slot: 0,
            live_count: 0,
            ephemeral_cursor: 32_768,
            port_range: (32_768, 60_999),
            ipv4_id: 1,
            checksum,
        }
    }

    pub fn set_local_port_range(&mut self, lo: u16, hi: u16) {
        self.port_range = (lo.max(1024), hi.max(lo.max(1024)));
        if self.ephemeral_cursor < self.port_range.0 || self.ephemeral_cursor > self.port_range.1 {
            self.ephemeral_cursor = self.port_range.0;
        }
    }

    pub fn live_count(&self) -> usize {
        self.live_count
    }

    #[inline]
    fn read_gen(&self, idx: usize) -> u32 {
        u32::from_le_bytes(self.headers.row_bytes(idx).try_into().unwrap())
    }

    #[inline]
    fn write_gen(&mut self, idx: usize, g: u32) {
        self.headers
            .row_bytes_mut(idx)
            .copy_from_slice(&g.to_le_bytes());
    }

    #[inline]
    pub fn is_live(&self, id: UdpSocketId) -> bool {
        let idx = id.index as usize;
        id.is_valid() && idx < (self.next_slot as usize) && self.read_gen(idx) == id.generation
    }

    pub fn socket(&mut self, domain: u16) -> Result<UdpSocketId, Errno> {
        if domain != AF_INET && domain != AF_INET6 {
            return Err(net_errno::EAFNOSUPPORT);
        }
        let idx = if let Some(slot) = self.free_list.pop() {
            slot as usize
        } else {
            let slot = self.next_slot as usize;
            self.next_slot += 1;
            self.headers.ensure_row(slot);
            self.rows.ensure_row(slot);
            self.rx_queues.push(VecDeque::new());
            self.err_queues.push(VecDeque::new());
            self.sockopts.push(SocketOptions::default());
            self.mcast_groups.push(Vec::new());
            self.mcast_groups_v6.push(Vec::new());
            self.inodes.push(0);
            self.bind_seq.push(0);
            self.last_rx_timestamp_us.push(None);
            slot
        };
        let prev = self.read_gen(idx);
        let new_gen = if prev == 0 {
            1
        } else if (prev & 1) == 0 {
            prev.wrapping_add(1)
        } else {
            prev.wrapping_add(2)
        };
        let new_gen = if new_gen == 0 { 1 } else { new_gen };
        self.write_gen(idx, new_gen);

        let ip_ver = if domain == AF_INET { 4 } else { 6 };
        let row = UdpRow {
            domain: domain as u8,
            local_ip_ver: ip_ver,
            remote_ip_ver: 0,
            ttl: 64,
            flags: 0,
            local_port: 0,
            remote_port: 0,
            pmtu: 1500,
            rcvbuf: DEFAULT_UDP_RCVBUF,
            sndbuf: DEFAULT_UDP_RCVBUF,
            last_error: 0,
            local_ip: [0; 16],
            remote_ip: [0; 16],
            rx_bytes: 0,
            _reserved: 0,
        };
        row.encode(self.rows.row_bytes_mut(idx));
        self.rx_queues[idx].clear();
        self.err_queues[idx].clear();
        self.mcast_groups[idx].clear();
        self.mcast_groups_v6[idx].clear();
        self.inodes[idx] = 0;
        self.bind_seq[idx] = 0;
        self.last_rx_timestamp_us[idx] = None;
        self.sockopts[idx] = SocketOptions {
            rcvbuf: DEFAULT_UDP_RCVBUF,
            sndbuf: DEFAULT_UDP_RCVBUF,
            ..Default::default()
        };
        self.live_count += 1;
        Ok(UdpSocketId::new(idx as u32, new_gen))
    }

    pub fn bind(&mut self, id: UdpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));
        if (row.flags & UDP_FLAG_BOUND) != 0 {
            return Err(Errno::EINVAL);
        }
        if (row.domain == AF_INET as u8 && addr.ip.version != 4)
            || (row.domain == AF_INET6 as u8 && addr.ip.version != 6)
        {
            return Err(Errno::EINVAL);
        }
        if row.domain == AF_INET6 as u8
            && (row.flags & UDP_FLAG_V6ONLY) != 0
            && addr.ip.to_v4_mapped().is_some()
        {
            return Err(net_errno::EADDRNOTAVAIL);
        }

        let port = if addr.port == 0 {
            match self.alloc_ephemeral_port(&addr.ip) {
                Ok(p) => p,
                Err(_) if (row.flags & UDP_FLAG_REUSEADDR) != 0 => {
                    self.alloc_reusable_ephemeral_port(idx, &row, &addr.ip)?
                }
                Err(_) => return Err(net_errno::EADDRINUSE),
            }
        } else {
            self.check_bind_conflict(idx, &row, &addr.ip, addr.port)?;
            addr.port
        };

        row.local_ip_ver = addr.ip.version;
        row.local_ip = addr.ip.bytes;
        row.local_port = port;
        row.flags |= UDP_FLAG_BOUND;
        row.flags &= !UDP_FLAG_IMPLICIT_BIND;
        if addr.ip.is_unspecified() {
            row.flags |= UDP_FLAG_BOUND_UNSPEC;
        } else {
            row.flags &= !UDP_FLAG_BOUND_UNSPEC;
        }
        row.encode(self.rows.row_bytes_mut(idx));
        self.bind_seq[idx] = self.next_bind_seq;
        self.next_bind_seq = self.next_bind_seq.wrapping_add(1);
        Ok(SocketAddr::new(addr.ip, port))
    }

    pub fn connect(
        &mut self,
        id: UdpSocketId,
        peer: SocketAddr,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
    ) -> Result<(), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));

        // AF_UNSPEC disconnects a connected UDP socket.
        if peer.ip.version == 0 {
            row.flags &= !UDP_FLAG_CONNECTED;
            row.remote_ip = [0; 16];
            row.remote_port = 0;
            row.remote_ip_ver = 0;
            if (row.flags & UDP_FLAG_IMPLICIT_BIND) != 0 {
                row.flags &= !(UDP_FLAG_BOUND | UDP_FLAG_IMPLICIT_BIND | UDP_FLAG_BOUND_UNSPEC);
                row.local_ip = [0; 16];
                row.local_port = 0;
                row.local_ip_ver = if row.domain == AF_INET as u8 { 4 } else { 6 };
            } else if (row.flags & UDP_FLAG_BOUND_UNSPEC) != 0 {
                let unspec = if row.domain == AF_INET as u8 {
                    IpAddrBytes::UNSPEC_V4
                } else {
                    IpAddrBytes::UNSPEC_V6
                };
                row.local_ip_ver = unspec.version;
                row.local_ip = unspec.bytes;
            }
            row.encode(self.rows.row_bytes_mut(idx));
            return Ok(());
        }

        // Linux treats `connect(0.0.0.0:port)` / `connect([::]:port)` as connecting to loopback.
        let effective_peer_ip = if peer.ip.is_unspecified() {
            if peer.ip.version == 4 {
                IpAddrBytes::LOOPBACK_V4
            } else {
                IpAddrBytes::LOOPBACK_V6
            }
        } else if peer.ip.to_v4_mapped().is_some_and(|v4| v4.is_unspecified()) {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::LOCALHOST)
        } else {
            peer.ip
        };

        let (wire_remote, resolved_local) = self.resolve_dual_stack_pair(
            &row,
            &effective_peer_ip,
            default_local_v4,
            default_local_v6,
        )?;
        let sock_local = if row.domain == AF_INET6 as u8 && resolved_local.version == 4 {
            IpAddrBytes::to_ipv6_mapped(resolved_local.to_v4().unwrap())
        } else {
            resolved_local
        };
        if (row.flags & UDP_FLAG_BOUND) == 0 {
            let port = self.alloc_ephemeral_port(&resolved_local)?;
            row.local_ip_ver = sock_local.version;
            row.local_ip = sock_local.bytes;
            row.local_port = port;
            row.flags |= UDP_FLAG_BOUND | UDP_FLAG_IMPLICIT_BIND;
        } else if row.local_addr().is_unspecified() {
            row.local_ip_ver = sock_local.version;
            row.local_ip = sock_local.bytes;
        }
        if peer.port == 0 {
            row.flags &= !UDP_FLAG_CONNECTED;
            row.remote_ip = [0; 16];
            row.remote_port = 0;
            row.remote_ip_ver = 0;
        } else {
            row.remote_ip_ver = wire_remote.version;
            row.remote_ip = wire_remote.bytes;
            row.remote_port = peer.port;
            row.flags |= UDP_FLAG_CONNECTED;
        }
        row.encode(self.rows.row_bytes_mut(idx));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sendto(
        &mut self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.sendto_with_overrides(
            id,
            payload,
            dest,
            UdpSendOverrides::default(),
            default_local_v4,
            default_local_v6,
            sink,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sendto_with_overrides(
        &mut self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        overrides: UdpSendOverrides,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));

        if row.last_error != 0 {
            let err = row.last_error;
            row.last_error = 0;
            row.encode(self.rows.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        let target = match dest {
            Some(d) => d,
            None => {
                if (row.flags & UDP_FLAG_CONNECTED) == 0 {
                    return Err(net_errno::EDESTADDRREQ);
                }
                SocketAddr::new(row.remote_addr(), row.remote_port)
            }
        };

        if target.port == 0 {
            return Err(Errno::EINVAL);
        }

        let (wire_dst, default_src) =
            self.resolve_dual_stack_pair(&row, &target.ip, default_local_v4, default_local_v6)?;

        if payload.len() > 65_507 {
            // Linux reports IPv6 oversized UDP payloads as a local error on `MSG_ERRQUEUE`
            // when `IPV6_RECVERR` is enabled (IPv4 / IPv4-mapped does not enqueue).
            if wire_dst.version == 6
                && self.sockopts[idx].ipv6_recverr
                && self.err_queues[idx].len() < MAX_UDP_ERR_QUEUE
            {
                self.err_queues[idx].push_back(UdpQueuedError {
                    payload: Vec::new(),
                    dst: SocketAddr::new(wire_dst, target.port),
                    offender: IpAddrBytes::UNSPEC_V6,
                    ee_errno: net_errno::EMSGSIZE.0 as u32,
                    ee_origin: 1, // SO_EE_ORIGIN_LOCAL
                    ee_type: 0,
                    ee_code: 0,
                    ee_info: 65_536, // loopback MTU (0x10000)
                    ee_data: 0,
                    ip_ver: 6,
                });
            }
            return Err(net_errno::EMSGSIZE);
        }

        let is_v4_multicast = wire_dst.version == 4 && (wire_dst.v4_octets()[0] & 0xf0) == 0xe0;
        let is_v4_broadcast = wire_dst.version == 4 && wire_dst.v4_octets() == [255, 255, 255, 255];
        let is_v6_multicast = wire_dst.version == 6 && wire_dst.bytes[0] == 0xff;

        if is_v4_broadcast && (row.flags & UDP_FLAG_BROADCAST) == 0 {
            return Err(Errno::EACCES);
        }

        let mcast_if_v4 = self.sockopts[idx].ip_multicast_if;
        let mcast_ifindex = self.sockopts[idx].ip_multicast_ifindex;
        let mcast_if_v6 = self.sockopts[idx].ipv6_multicast_if;

        let src_ip = if (row.flags & UDP_FLAG_BOUND) != 0 {
            let bound = row.local_addr();
            if is_v4_multicast && mcast_if_v4 != [0; 4] {
                IpAddrBytes::from_v4(Ipv4Addr::from(mcast_if_v4))
            } else if is_v4_multicast && mcast_ifindex == 1 {
                IpAddrBytes::LOOPBACK_V4
            } else if is_v6_multicast && mcast_if_v6 == 1 {
                IpAddrBytes::LOOPBACK_V6
            } else if wire_dst.version == 4 {
                if let Some(v4) = bound.to_v4() {
                    if v4.is_unspecified() {
                        if is_v4_broadcast {
                            IpAddrBytes::LOOPBACK_V4
                        } else {
                            default_src
                        }
                    } else {
                        IpAddrBytes::from_v4(v4)
                    }
                } else {
                    default_src
                }
            } else if bound.is_unspecified() {
                default_src
            } else {
                bound
            }
        } else {
            let eff_src = if is_v4_multicast && mcast_if_v4 != [0; 4] {
                IpAddrBytes::from_v4(Ipv4Addr::from(mcast_if_v4))
            } else if (is_v4_multicast && mcast_ifindex == 1) || is_v4_broadcast {
                IpAddrBytes::LOOPBACK_V4
            } else if is_v6_multicast && mcast_if_v6 == 1 {
                IpAddrBytes::LOOPBACK_V6
            } else {
                default_src
            };
            let port = self.alloc_ephemeral_port(&eff_src)?;
            if row.domain == AF_INET as u8 {
                row.local_ip_ver = eff_src.version;
                row.local_ip = eff_src.bytes;
                row.flags |= UDP_FLAG_BOUND;
            } else {
                row.local_ip_ver = IpAddrBytes::UNSPEC_V6.version;
                row.local_ip = IpAddrBytes::UNSPEC_V6.bytes;
                row.flags |= UDP_FLAG_BOUND | UDP_FLAG_BOUND_UNSPEC;
            }
            row.local_port = port;
            row.encode(self.rows.row_bytes_mut(idx));
            eff_src
        };

        // On Linux, multicast packets sent out the loopback interface (`lo`, 127.0.0.1 / ::1)
        // always loop back to local receivers even when `IP_MULTICAST_LOOP`/`IPV6_MULTICAST_LOOP` == 0.
        // Only non-loopback interfaces suppress the local loopback copy when disabled.
        let total_len = udp_packet_len(wire_dst.version, payload.len());
        let mut nic_flags = 0u16;
        if self.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        let o = self.sockopts[idx];
        let is_local = (src_ip.is_loopback() && wire_dst.is_loopback())
            || ((is_v4_multicast || is_v4_broadcast) && src_ip.is_loopback())
            || (is_v6_multicast && (src_ip.is_loopback() || o.ipv6_multicast_loop));
        if !is_local {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let ipv4_id = self.ipv4_id;
        self.ipv4_id = self.ipv4_id.wrapping_add(1);
        let (ttl, tos) = if wire_dst.version == 4 {
            let ttl = overrides.ip_ttl.unwrap_or_else(|| {
                if is_v4_multicast {
                    o.ip_multicast_ttl
                } else {
                    o.ip_ttl.clamp(1, 255) as u8
                }
            });
            let tos = overrides.ip_tos.unwrap_or(o.ip_tos);
            (ttl, tos)
        } else {
            let ttl = overrides.ipv6_hoplimit.unwrap_or_else(|| {
                if is_v6_multicast {
                    o.ipv6_multicast_hops.clamp(0, 255) as u8
                } else {
                    o.ipv6_unicast_hops.clamp(1, 255) as u8
                }
            });
            let tos = overrides.ipv6_tclass.unwrap_or(o.ipv6_tclass);
            (ttl, tos)
        };
        let csum = self.checksum;

        let accepted = sink.emit_in_place(frame_meta, total_len, |dst_buf| {
            write_ip_udp_with_tos_into(
                dst_buf,
                &src_ip,
                &wire_dst,
                row.local_port,
                target.port,
                ipv4_id,
                ttl,
                tos,
                payload,
                csum,
            );
        });
        if !accepted {
            return Err(Errno::EAGAIN);
        }
        Ok(payload.len())
    }

    pub fn recvfrom(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags), Errno> {
        let (n, src, out_flags, _meta) = self.recvfrom_with_meta(id, dst, flags)?;
        Ok((n, src, out_flags))
    }

    /// Receive a UDP datagram along with its full ancillary-cmsg metadata ([`UdpRecvMeta`]).
    pub fn recvfrom_with_meta(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags, UdpRecvMeta), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));

        if row.last_error != 0 {
            let err = row.last_error;
            row.last_error = 0;
            row.encode(self.rows.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        let peek = flags.contains(MsgFlags::PEEK);
        let dgram = if peek {
            self.rx_queues[idx].front().cloned().ok_or(Errno::EAGAIN)?
        } else {
            let d = self.rx_queues[idx].pop_front().ok_or(Errno::EAGAIN)?;
            row.rx_bytes = row.rx_bytes.saturating_sub(d.payload.len() as u32);
            row.encode(self.rows.row_bytes_mut(idx));
            d
        };

        let copy_len = dst.len().min(dgram.payload.len());
        dst[..copy_len].copy_from_slice(&dgram.payload[..copy_len]);
        let mut out_flags = MsgFlags::EMPTY;
        let ret_len = if dgram.payload.len() > dst.len() {
            out_flags |= MsgFlags::TRUNC;
            if flags.contains(MsgFlags::TRUNC) {
                dgram.payload.len()
            } else {
                copy_len
            }
        } else {
            copy_len
        };

        let ip_ver = dgram.dst.ip.version;
        // Map IPv4 peer address to ::ffff:a.b.c.d for AF_INET6 dual-stack sockets!
        let peer = if row.domain == AF_INET6 as u8 && dgram.src.ip.version == 4 {
            SocketAddr::new(
                IpAddrBytes::to_ipv6_mapped(dgram.src.ip.to_v4().unwrap()),
                dgram.src.port,
            )
        } else {
            dgram.src
        };

        let orig_dst = if row.domain == AF_INET6 as u8 && dgram.dst.ip.version == 4 {
            SocketAddr::new(
                IpAddrBytes::to_ipv6_mapped(dgram.dst.ip.to_v4().unwrap()),
                dgram.dst.port,
            )
        } else {
            dgram.dst
        };

        let o = self.sockopts[idx];
        // Linux `sock_recv_timestamp`: record `sk_stamp` for `SIOCGSTAMP` only when
        // `SO_TIMESTAMP` is NOT enabled (otherwise the timestamp is delivered via cmsg
        // and any prior `sk_stamp` is preserved).
        if !o.timestamp {
            self.last_rx_timestamp_us[idx] = Some(dgram.rx_timestamp_us.max(1));
        }

        let meta = UdpRecvMeta {
            orig_dst,
            ip_ver,
            ttl: dgram.ttl,
            tos: dgram.tos,
            rx_timestamp_us: dgram.rx_timestamp_us.max(1),
            opts: o,
        };

        Ok((ret_len, peer, out_flags, meta))
    }

    /// Return the last received datagram timestamp for `SIOCGSTAMP`, if any.
    pub fn last_rx_timestamp_us(&self, id: UdpSocketId) -> Result<Option<u64>, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        Ok(self.last_rx_timestamp_us[id.index as usize])
    }

    /// Check whether UDP socket `id` has an explicit IPv4 multicast send interface
    /// (either `IP_MULTICAST_IF` or bound to a specific non-unspecified IPv4 address).
    pub fn has_multicast_send_if(&self, id: UdpSocketId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let idx = id.index as usize;
        let opts = self.sockopts[idx];
        if opts.ip_multicast_if != [0; 4] || opts.ip_multicast_ifindex > 0 {
            return true;
        }
        let row = UdpRow::decode(self.rows.row_bytes(idx));
        (row.flags & UDP_FLAG_BOUND) != 0 && !row.local_addr().is_unspecified()
    }

    /// Check whether UDP socket `id` has an explicit IPv6 multicast send interface
    /// (either `IPV6_MULTICAST_IF` or bound to a specific non-unspecified IPv6 address).
    pub fn has_multicast_send_if_v6(&self, id: UdpSocketId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let idx = id.index as usize;
        if self.sockopts[idx].ipv6_multicast_if > 0 {
            return true;
        }
        let row = UdpRow::decode(self.rows.row_bytes(idx));
        (row.flags & UDP_FLAG_BOUND) != 0 && !row.local_addr().is_unspecified()
    }

    /// Deliver an incoming UDP datagram to the best-matching socket (connected > exact > wildcard),
    /// or fan out to all matching receivers for IPv4 multicast / broadcast.
    pub fn on_udp_datagram(
        &mut self,
        dgram: &ParsedUdpDatagram<'_>,
        actions: &mut DeferredActions,
    ) -> UdpDeliverOutcome {
        self.on_udp_datagram_at(dgram, 1, actions)
    }

    /// Deliver an incoming UDP datagram with an explicit receive timestamp (`now_us`).
    pub fn on_udp_datagram_at(
        &mut self,
        dgram: &ParsedUdpDatagram<'_>,
        now_us: u64,
        actions: &mut DeferredActions,
    ) -> UdpDeliverOutcome {
        let is_v4_multicast =
            dgram.dst_ip.version == 4 && (dgram.dst_ip.v4_octets()[0] & 0xf0) == 0xe0;
        let is_v4_broadcast =
            dgram.dst_ip.version == 4 && dgram.dst_ip.v4_octets() == [255, 255, 255, 255];
        let is_v6_multicast = dgram.dst_ip.version == 6 && dgram.dst_ip.bytes[0] == 0xff;

        if is_v4_multicast || is_v4_broadcast || is_v6_multicast {
            // Linux `IP_MULTICAST_ALL` / `IPV6_MULTICAST_ALL` defaults to enabled:
            // as long as at least one live socket has joined the multicast group,
            // all matching bound sockets receive packets for that group; once the
            // last membership is dropped, reception stops.
            if is_v4_multicast {
                let group_v4 = dgram.dst_ip.v4_octets();
                let any_member = (0..(self.next_slot as usize)).any(|i| {
                    (self.read_gen(i) & 1) == 1 && self.mcast_groups[i].contains(&group_v4)
                });
                if !any_member {
                    return UdpDeliverOutcome::QueueFull;
                }
            } else if is_v6_multicast {
                let group_v6 = dgram.dst_ip.bytes;
                let any_member = (0..(self.next_slot as usize)).any(|i| {
                    (self.read_gen(i) & 1) == 1
                        && self.mcast_groups_v6[i].iter().any(|(g, _)| *g == group_v6)
                });
                if !any_member {
                    return UdpDeliverOutcome::QueueFull;
                }
            }
            let mut delivered_any: Option<UdpSocketId> = None;
            for idx in 0..(self.next_slot as usize) {
                let slot_gen = self.read_gen(idx);
                if (slot_gen & 1) == 0 {
                    continue;
                }
                let mut row = UdpRow::decode(self.rows.row_bytes(idx));
                if (row.flags & UDP_FLAG_BOUND) == 0 || row.local_port != dgram.dst_port {
                    continue;
                }
                if self.addr_matches_dst(&row, &dgram.dst_ip) == 0 {
                    continue;
                }
                if (row.flags & UDP_FLAG_CONNECTED) != 0
                    && (row.remote_port != dgram.src_port || row.remote_addr() != dgram.src_ip)
                {
                    continue;
                }
                if self.rx_queues[idx].len() >= MAX_UDP_RX_QUEUE_PACKETS
                    || (!self.rx_queues[idx].is_empty()
                        && row.rx_bytes.saturating_add(dgram.payload.len() as u32) > row.rcvbuf)
                {
                    continue;
                }
                let id = UdpSocketId::new(idx as u32, slot_gen);
                self.rx_queues[idx].push_back(UdpRxDatagram {
                    src: SocketAddr::new(dgram.src_ip, dgram.src_port),
                    dst: SocketAddr::new(dgram.dst_ip, dgram.dst_port),
                    ttl: dgram.ttl,
                    tos: dgram.dscp_ecn,
                    rx_timestamp_us: now_us.max(1),
                    payload: dgram.payload.to_vec(),
                });
                row.rx_bytes = row.rx_bytes.saturating_add(dgram.payload.len() as u32);
                row.encode(self.rows.row_bytes_mut(idx));
                actions.push_wake(id.wait_token(), Readiness::IN);
                delivered_any = Some(id);
            }
            return match delivered_any {
                Some(id) => UdpDeliverOutcome::Delivered(id),
                None => UdpDeliverOutcome::QueueFull,
            };
        }

        let mut connected_matches = Vec::new();
        let mut exact_matches = Vec::new();
        let mut wildcard_matches = Vec::new();

        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_gen(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let row = UdpRow::decode(self.rows.row_bytes(idx));
            if (row.flags & UDP_FLAG_BOUND) == 0 || row.local_port != dgram.dst_port {
                continue;
            }
            let id = UdpSocketId::new(idx as u32, slot_gen);

            // Check connected peer match first.
            if (row.flags & UDP_FLAG_CONNECTED) != 0 {
                if row.remote_port != dgram.src_port || row.remote_addr() != dgram.src_ip {
                    continue;
                }
                if self.addr_matches_dst(&row, &dgram.dst_ip) > 0 {
                    connected_matches.push(id);
                }
                continue;
            }

            match self.addr_matches_dst(&row, &dgram.dst_ip) {
                2 => exact_matches.push(id),
                1 => wildcard_matches.push(id),
                _ => {}
            }
        }

        let pool = if !connected_matches.is_empty() {
            connected_matches
        } else if !exact_matches.is_empty() {
            exact_matches
        } else if !wildcard_matches.is_empty() {
            wildcard_matches
        } else {
            return UdpDeliverOutcome::PortUnreachable;
        };

        let chosen = if pool.len() == 1 {
            pool[0]
        } else {
            let reuseport = pool.iter().all(|id| {
                let r = UdpRow::decode(self.rows.row_bytes(id.index as usize));
                (r.flags & UDP_FLAG_REUSEPORT) != 0
            });
            if reuseport {
                let h = flow_hash_from_tuple(
                    &dgram.dst_ip,
                    &dgram.src_ip,
                    dgram.dst_port,
                    dgram.src_port,
                );
                pool[(h as usize) % pool.len()]
            } else {
                // Linux unicast SO_REUSEADDR delivers to the most recently bound socket.
                *pool
                    .iter()
                    .max_by_key(|id| self.bind_seq[id.index as usize])
                    .expect("non-empty pool")
            }
        };
        let idx = chosen.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));
        if self.rx_queues[idx].len() >= MAX_UDP_RX_QUEUE_PACKETS
            || (!self.rx_queues[idx].is_empty()
                && row.rx_bytes.saturating_add(dgram.payload.len() as u32) > row.rcvbuf)
        {
            return UdpDeliverOutcome::QueueFull;
        }

        self.rx_queues[idx].push_back(UdpRxDatagram {
            src: SocketAddr::new(dgram.src_ip, dgram.src_port),
            dst: SocketAddr::new(dgram.dst_ip, dgram.dst_port),
            ttl: dgram.ttl,
            tos: dgram.dscp_ecn,
            rx_timestamp_us: now_us.max(1),
            payload: dgram.payload.to_vec(),
        });
        row.rx_bytes = row.rx_bytes.saturating_add(dgram.payload.len() as u32);
        row.encode(self.rows.row_bytes_mut(idx));
        actions.push_wake(chosen.wait_token(), Readiness::IN);
        UdpDeliverOutcome::Delivered(chosen)
    }

    /// Propagate an ICMP error (`PortUnreachable`, `PacketTooBig`, etc.) to a connected UDP socket.
    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_error(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        new_pmtu: Option<u32>,
        offender: &IpAddrBytes,
        icmp_type: u8,
        icmp_code: u8,
        quoted_payload: &[u8],
        actions: &mut DeferredActions,
    ) -> bool {
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_gen(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let mut row = UdpRow::decode(self.rows.row_bytes(idx));
            if (row.flags & UDP_FLAG_CONNECTED) == 0 {
                continue;
            }
            if row.local_port == local_port
                && row.remote_port == remote_port
                && row.remote_addr() == *remote_ip
                && self.addr_matches_dst(&row, local_ip) > 0
            {
                row.last_error = errno.0;
                if let Some(mtu) = new_pmtu {
                    row.pmtu = mtu.clamp(576, 65535) as u16;
                }
                row.encode(self.rows.row_bytes_mut(idx));
                let recverr = if local_ip.version == 4 {
                    self.sockopts[idx].ip_recverr
                } else {
                    self.sockopts[idx].ipv6_recverr
                };
                if recverr && self.err_queues[idx].len() < MAX_UDP_ERR_QUEUE {
                    self.err_queues[idx].push_back(UdpQueuedError {
                        payload: quoted_payload[..quoted_payload.len().min(1280)].to_vec(),
                        dst: SocketAddr::new(*remote_ip, remote_port),
                        offender: *offender,
                        ee_errno: errno.0 as u32,
                        ee_origin: if local_ip.version == 4 { 2 } else { 3 }, // SO_EE_ORIGIN_ICMP / ICMP6
                        ee_type: icmp_type,
                        ee_code: icmp_code,
                        ee_info: new_pmtu.unwrap_or(0),
                        ee_data: 0,
                        ip_ver: local_ip.version,
                    });
                }
                let id = UdpSocketId::new(idx as u32, slot_gen);
                actions.push_wake(id.wait_token(), Readiness::ERR | Readiness::IN);
                return true;
            }
        }
        false
    }

    /// Dequeue (or peek) one queued extended error for `recvmsg(MSG_ERRQUEUE)`.
    pub fn recv_errqueue(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, UdpQueuedError, MsgFlags), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let peek = flags.contains(MsgFlags::PEEK);
        let trunc_req = flags.contains(MsgFlags::TRUNC);

        let err = if peek {
            self.err_queues[idx].front().cloned().ok_or(Errno::EAGAIN)?
        } else {
            self.err_queues[idx].pop_front().ok_or(Errno::EAGAIN)?
        };

        if !peek {
            let mut row = UdpRow::decode(self.rows.row_bytes(idx));
            row.last_error = self.err_queues[idx]
                .front()
                .map_or(0, |next| next.ee_errno as i32);
            row.encode(self.rows.row_bytes_mut(idx));
        }

        let full_len = err.payload.len();
        let copy_len = full_len.min(dst.len());
        dst[..copy_len].copy_from_slice(&err.payload[..copy_len]);
        let mut out_flags = MsgFlags::from_bits(MSG_ERRQUEUE_BIT);
        if copy_len < full_len {
            out_flags |= MsgFlags::TRUNC;
        }
        let ret_len = if trunc_req { full_len } else { copy_len };
        Ok((ret_len, err, out_flags))
    }

    pub fn poll_readiness(&self, id: UdpSocketId) -> Readiness {
        if !self.is_live(id) {
            return Readiness::NVAL;
        }
        let idx = id.index as usize;
        let row = UdpRow::decode(self.rows.row_bytes(idx));
        let mut r = Readiness::OUT;
        if !self.rx_queues[idx].is_empty() {
            r |= Readiness::IN;
        }
        if row.last_error != 0 || !self.err_queues[idx].is_empty() {
            r |= Readiness::ERR | Readiness::IN;
        }
        r
    }

    pub fn local_addr(&self, id: UdpSocketId) -> Option<SocketAddr> {
        if !self.is_live(id) {
            return None;
        }
        let row = UdpRow::decode(self.rows.row_bytes(id.index as usize));
        Some(SocketAddr::new(row.local_addr(), row.local_port))
    }

    /// Return the local bound address of `id` (`getsockname(2)`), mapping dual-stack
    /// IPv4 addresses on `AF_INET6` sockets to RFC 4291 IPv4-mapped IPv6 addresses.
    pub fn getsockname(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let row = UdpRow::decode(self.rows.row_bytes(id.index as usize));
        let ip = row.local_addr();
        let ip = if row.domain == AF_INET6 as u8 && ip.version == 4 {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(ip.v4_octets()))
        } else {
            ip
        };
        Ok(SocketAddr::new(ip, row.local_port))
    }

    /// Return the connected peer address of `id` (`getpeername(2)`).
    pub fn getpeername(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let row = UdpRow::decode(self.rows.row_bytes(id.index as usize));
        if (row.flags & UDP_FLAG_CONNECTED) == 0 {
            return Err(net_errno::ENOTCONN);
        }
        let ip = row.remote_addr();
        let ip = if row.domain == AF_INET6 as u8 && ip.version == 4 {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(ip.v4_octets()))
        } else {
            ip
        };
        Ok(SocketAddr::new(ip, row.remote_port))
    }

    /// Return the size in bytes of the next pending datagram (`FIONREAD`/`SIOCINQ`).
    pub fn unread_bytes(&self, id: UdpSocketId) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        Ok(self.rx_queues[id.index as usize]
            .front()
            .map_or(0, |d| d.payload.len()))
    }

    pub fn pmtu(&self, id: UdpSocketId) -> Option<u16> {
        if !self.is_live(id) {
            return None;
        }
        Some(UdpRow::decode(self.rows.row_bytes(id.index as usize)).pmtu)
    }

    pub fn setsockopt(
        &mut self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));
        let mut adapter = UdpSockoptAdapter {
            domain: row.domain as i32,
            opts: &mut self.sockopts[idx],
            mcast_groups: &mut self.mcast_groups[idx],
            mcast_groups_v6: &mut self.mcast_groups_v6[idx],
        };
        sockopt::setsockopt(&mut adapter, level, optname, val)?;
        let o = self.sockopts[idx];
        let set_bit = |f: &mut u16, b: u16, on: bool| {
            if on {
                *f |= b;
            } else {
                *f &= !b;
            }
        };
        set_bit(&mut row.flags, UDP_FLAG_REUSEADDR, o.reuse_addr);
        set_bit(&mut row.flags, UDP_FLAG_REUSEPORT, o.reuse_port);
        set_bit(&mut row.flags, UDP_FLAG_BROADCAST, o.broadcast);
        set_bit(&mut row.flags, UDP_FLAG_V6ONLY, o.ipv6_v6only);
        row.rcvbuf = o.rcvbuf;
        row.sndbuf = o.sndbuf;
        row.ttl = if row.domain == AF_INET as u8 {
            o.ip_ttl.clamp(1, 255) as u8
        } else {
            o.ipv6_unicast_hops.clamp(1, 255) as u8
        };
        row.encode(self.rows.row_bytes_mut(idx));
        Ok(())
    }

    pub fn getsockopt(
        &mut self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));
        if level == crate::abi::SOL_SOCKET && optname == 4
        /* SO_ERROR */
        {
            self.sockopts[idx].last_error = row.last_error;
            row.last_error = 0;
            row.encode(self.rows.row_bytes_mut(idx));
        }
        let mut adapter = UdpSockoptAdapter {
            domain: row.domain as i32,
            opts: &mut self.sockopts[idx],
            mcast_groups: &mut self.mcast_groups[idx],
            mcast_groups_v6: &mut self.mcast_groups_v6[idx],
        };
        sockopt::getsockopt(&mut adapter, level, optname, out)
    }

    pub fn close(&mut self, id: UdpSocketId) -> Result<(), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        self.rx_queues[idx].clear();
        self.err_queues[idx].clear();
        self.mcast_groups[idx].clear();
        self.mcast_groups_v6[idx].clear();
        self.inodes[idx] = 0;
        UdpRow::default().encode(self.rows.row_bytes_mut(idx));
        self.write_gen(idx, id.generation.wrapping_add(1));
        self.free_list.push(id.index);
        self.live_count = self.live_count.saturating_sub(1);
        Ok(())
    }

    pub fn set_inode(&mut self, id: UdpSocketId, inode: u64) {
        if self.is_live(id) {
            self.inodes[id.index as usize] = inode;
        }
    }

    pub fn collect_proc_entries(&self) -> Vec<UdpProcEntry> {
        let mut out = Vec::new();
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_gen(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let row = UdpRow::decode(self.rows.row_bytes(idx));
            if (row.flags & UDP_FLAG_BOUND) == 0 || row.local_port == 0 {
                continue;
            }
            let connected = (row.flags & UDP_FLAG_CONNECTED) != 0;
            let remote_ip = if connected {
                row.remote_addr()
            } else if row.local_ip_ver == 4 {
                IpAddrBytes::UNSPEC_V4
            } else {
                IpAddrBytes::UNSPEC_V6
            };
            out.push(UdpProcEntry {
                id: UdpSocketId::new(idx as u32, slot_gen),
                inode: self.inodes[idx],
                ip_version: row.local_ip_ver,
                local_ip: row.local_addr(),
                local_port: row.local_port,
                remote_ip,
                remote_port: if connected { row.remote_port } else { 0 },
                connected,
                rx_queue: row.rx_bytes,
            });
        }
        out
    }

    pub fn snapshot(&self) -> UdpTableSnapshot {
        let mut rx_queues = Vec::new();
        for idx in 0..(self.next_slot as usize) {
            if (self.read_gen(idx) & 1) == 1 && !self.rx_queues[idx].is_empty() {
                rx_queues.push((idx as u32, self.rx_queues[idx].iter().cloned().collect()));
            }
        }
        UdpTableSnapshot {
            next_slot: self.next_slot,
            ephemeral_cursor: self.ephemeral_cursor,
            port_range: self.port_range,
            headers: self.headers.snapshot_all_pages(),
            rows: self.rows.snapshot_all_pages(),
            rx_queues,
        }
    }

    pub fn restore(snap: &UdpTableSnapshot, checksum: ChecksumMode) -> Result<Self, SnapshotError> {
        let headers = ColumnStore::restore_from_pages(&snap.headers)?;
        let rows = ColumnStore::restore_from_pages(&snap.rows)?;
        let n = snap.next_slot as usize;
        let mut rx_queues = vec![VecDeque::new(); n];
        let err_queues = vec![VecDeque::new(); n];
        let mut sockopts = Vec::with_capacity(n);
        let mut free_list = Vec::new();
        let mut live_count = 0usize;

        for idx in 0..n {
            let g = u32::from_le_bytes(headers.row_bytes(idx).try_into().unwrap());
            let r = UdpRow::decode(rows.row_bytes(idx));
            let mut o = SocketOptions::default();
            if (g & 1) == 1 {
                live_count += 1;
                o.reuse_addr = (r.flags & UDP_FLAG_REUSEADDR) != 0;
                o.reuse_port = (r.flags & UDP_FLAG_REUSEPORT) != 0;
                o.broadcast = (r.flags & UDP_FLAG_BROADCAST) != 0;
                o.ipv6_v6only = (r.flags & UDP_FLAG_V6ONLY) != 0;
                o.rcvbuf = r.rcvbuf;
                o.sndbuf = r.sndbuf;
                o.ip_ttl = r.ttl as i32;
                o.ipv6_unicast_hops = r.ttl as i32;
            } else {
                free_list.push(idx as u32);
            }
            sockopts.push(o);
        }
        for (slot, q) in &snap.rx_queues {
            if (*slot as usize) < n {
                rx_queues[*slot as usize] = q.iter().cloned().collect();
            }
        }

        let bind_seq: Vec<u64> = (0..n).map(|i| (i as u64) + 1).collect();
        let next_bind_seq = (n as u64) + 1;
        let mcast_groups = vec![Vec::new(); n];
        let mcast_groups_v6 = vec![Vec::new(); n];
        let inodes = vec![0; n];
        let last_rx_timestamp_us = vec![None; n];

        Ok(Self {
            headers,
            rows,
            rx_queues,
            err_queues,
            sockopts,
            mcast_groups,
            mcast_groups_v6,
            inodes,
            bind_seq,
            last_rx_timestamp_us,
            next_bind_seq,
            free_list,
            next_slot: snap.next_slot,
            live_count,
            ephemeral_cursor: snap.ephemeral_cursor,
            port_range: snap.port_range,
            ipv4_id: 1,
            checksum,
        })
    }

    // Internal matching helpers:

    /// Returns `2` for exact IP match, `1` for wildcard match, `0` for no match.
    fn addr_matches_dst(&self, row: &UdpRow, dst_ip: &IpAddrBytes) -> u8 {
        let local = row.local_addr();
        if dst_ip.version == 4 {
            if local.version == 4 {
                if local.v4_octets() == dst_ip.v4_octets() {
                    2
                } else if local.is_unspecified() {
                    1
                } else {
                    0
                }
            } else if local.version == 6 && (row.flags & UDP_FLAG_V6ONLY) == 0 {
                if let Some(m) = local.to_v4_mapped() {
                    if m.octets() == dst_ip.v4_octets() {
                        2
                    } else if m.is_unspecified() {
                        1
                    } else {
                        0
                    }
                } else if local.is_unspecified() {
                    1
                } else {
                    0
                }
            } else {
                0
            }
        } else if local.version == 6 && local.to_v4_mapped().is_none() {
            if local.bytes == dst_ip.bytes {
                2
            } else if local.is_unspecified() {
                1
            } else {
                0
            }
        } else {
            0
        }
    }

    fn resolve_dual_stack_pair(
        &self,
        row: &UdpRow,
        target_ip: &IpAddrBytes,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
    ) -> Result<(IpAddrBytes, IpAddrBytes), Errno> {
        if row.domain == AF_INET as u8 {
            if target_ip.version != 4 {
                return Err(net_errno::EAFNOSUPPORT);
            }
            let src = if target_ip.is_loopback() {
                IpAddrBytes::LOOPBACK_V4
            } else {
                IpAddrBytes::from_v4(default_local_v4)
            };
            Ok((*target_ip, src))
        } else {
            let bound_addr = if (row.flags & UDP_FLAG_BOUND) != 0 {
                Some(row.local_addr())
            } else {
                None
            };
            if target_ip.version == 4 {
                if (row.flags & UDP_FLAG_V6ONLY) != 0 {
                    return Err(net_errno::ENETUNREACH);
                }
                if (row.flags & UDP_FLAG_IMPLICIT_BIND) == 0
                    && let Some(bound) = bound_addr
                    && !bound.is_unspecified()
                    && bound.version == 6
                    && bound.to_v4_mapped().is_none()
                {
                    return Err(net_errno::ENETUNREACH);
                }
                let src = if target_ip.is_loopback() {
                    IpAddrBytes::LOOPBACK_V4
                } else {
                    IpAddrBytes::from_v4(default_local_v4)
                };
                return Ok((*target_ip, src));
            }
            if let Some(mapped) = target_ip.to_v4_mapped() {
                if (row.flags & UDP_FLAG_V6ONLY) != 0 {
                    return Err(net_errno::ENETUNREACH);
                }
                if (row.flags & UDP_FLAG_IMPLICIT_BIND) == 0
                    && let Some(bound) = bound_addr
                    && !bound.is_unspecified()
                    && bound.version == 6
                    && bound.to_v4_mapped().is_none()
                {
                    return Err(net_errno::ENETUNREACH);
                }
                let src = if mapped.is_loopback() {
                    IpAddrBytes::LOOPBACK_V4
                } else {
                    IpAddrBytes::from_v4(default_local_v4)
                };
                Ok((IpAddrBytes::from_v4(mapped), src))
            } else {
                if let Some(bound) = bound_addr
                    && (bound.version == 4 || bound.to_v4_mapped().is_some())
                {
                    return Err(net_errno::EAFNOSUPPORT);
                }
                let src = if target_ip.is_loopback() {
                    IpAddrBytes::LOOPBACK_V6
                } else {
                    IpAddrBytes::v6(default_local_v6)
                };
                Ok((*target_ip, src))
            }
        }
    }

    fn check_bind_conflict(
        &self,
        self_idx: usize,
        self_row: &UdpRow,
        ip: &IpAddrBytes,
        port: u16,
    ) -> Result<(), Errno> {
        for idx in 0..(self.next_slot as usize) {
            if idx == self_idx || (self.read_gen(idx) & 1) == 0 {
                continue;
            }
            let other = UdpRow::decode(self.rows.row_bytes(idx));
            if (other.flags & UDP_FLAG_BOUND) == 0 || other.local_port != port {
                continue;
            }
            let other_ip = other.local_addr();
            let overlaps = (other_ip.version == ip.version
                && (other_ip == *ip || other_ip.is_unspecified() || ip.is_unspecified()))
                || (other_ip.version == 6
                    && ip.version == 4
                    && other_ip.is_unspecified()
                    && (other.flags & UDP_FLAG_V6ONLY) == 0)
                || (other_ip.version == 4
                    && ip.version == 6
                    && ip.is_unspecified()
                    && (self_row.flags & UDP_FLAG_V6ONLY) == 0);
            if overlaps {
                let reuse_ok = ((self_row.flags & UDP_FLAG_REUSEPORT) != 0
                    && (other.flags & UDP_FLAG_REUSEPORT) != 0)
                    || ((self_row.flags & UDP_FLAG_REUSEADDR) != 0
                        && (other.flags & UDP_FLAG_REUSEADDR) != 0);
                if !reuse_ok {
                    return Err(net_errno::EADDRINUSE);
                }
            }
        }
        Ok(())
    }

    fn alloc_ephemeral_port(&mut self, ip: &IpAddrBytes) -> Result<u16, Errno> {
        let (lo, hi) = self.port_range;
        let span = (hi.saturating_sub(lo) as usize) + 1;
        for _ in 0..span {
            let p = self.ephemeral_cursor;
            self.ephemeral_cursor = if p >= hi { lo } else { p + 1 };
            let used = (0..(self.next_slot as usize)).any(|idx| {
                if (self.read_gen(idx) & 1) == 0 {
                    return false;
                }
                let r = UdpRow::decode(self.rows.row_bytes(idx));
                (r.flags & UDP_FLAG_BOUND) != 0
                    && r.local_port == p
                    && (r.local_ip_ver == ip.version || r.local_ip_ver == 6)
            });
            if !used {
                return Ok(p);
            }
        }
        Err(net_errno::EADDRNOTAVAIL)
    }

    fn alloc_reusable_ephemeral_port(
        &mut self,
        self_idx: usize,
        self_row: &UdpRow,
        ip: &IpAddrBytes,
    ) -> Result<u16, Errno> {
        let (lo, hi) = self.port_range;
        let span = (hi.saturating_sub(lo) as usize) + 1;
        for _ in 0..span {
            let p = self.ephemeral_cursor;
            self.ephemeral_cursor = if p >= hi { lo } else { p + 1 };
            if self.check_bind_conflict(self_idx, self_row, ip, p).is_ok() {
                return Ok(p);
            }
        }
        Err(net_errno::EADDRINUSE)
    }
}

struct UdpSockoptAdapter<'a> {
    domain: i32,
    opts: &'a mut SocketOptions,
    mcast_groups: &'a mut Vec<[u8; 4]>,
    mcast_groups_v6: &'a mut Vec<([u8; 16], u32)>,
}

impl SockoptTarget for UdpSockoptAdapter<'_> {
    fn domain(&self) -> i32 {
        self.domain
    }
    fn sock_type(&self) -> i32 {
        SOCK_DGRAM
    }
    fn protocol(&self) -> i32 {
        IPPROTO_UDP
    }
    fn is_listening(&self) -> bool {
        false
    }
    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }
    fn options(&self) -> &SocketOptions {
        self.opts
    }
    fn options_mut(&mut self) -> &mut SocketOptions {
        self.opts
    }
    fn supports_ip_opts(&self) -> bool {
        true
    }
    fn supports_ipv6_opts(&self) -> bool {
        self.domain == AF_INET6 as i32
    }
    fn add_ip_membership(
        &mut self,
        group: [u8; 4],
        _iface: [u8; 4],
        ifindex: i32,
    ) -> Result<(), Errno> {
        if (group[0] & 0xf0) != 0xe0 {
            return Err(Errno::EINVAL);
        }
        if ifindex < 0 || (ifindex > 0 && ifindex != 1 && ifindex != 2) {
            return Err(Errno::ENODEV);
        }
        if self.mcast_groups.contains(&group) {
            return Err(net_errno::EADDRINUSE);
        }
        self.mcast_groups.push(group);
        Ok(())
    }
    fn drop_ip_membership(
        &mut self,
        group: [u8; 4],
        _iface: [u8; 4],
        ifindex: i32,
    ) -> Result<(), Errno> {
        if (group[0] & 0xf0) != 0xe0 {
            return Err(Errno::EINVAL);
        }
        if ifindex < 0 || (ifindex > 0 && ifindex != 1 && ifindex != 2) {
            return Err(Errno::ENODEV);
        }
        let Some(pos) = self.mcast_groups.iter().position(|g| *g == group) else {
            return Err(net_errno::EADDRNOTAVAIL);
        };
        self.mcast_groups.swap_remove(pos);
        Ok(())
    }
    fn add_ipv6_membership(&mut self, group: [u8; 16], ifindex: u32) -> Result<(), Errno> {
        if group[0] != 0xff {
            return Err(Errno::EINVAL);
        }
        let resolved_if = match ifindex {
            0 => 2,
            1 | 2 => ifindex,
            _ => return Err(Errno::ENODEV),
        };
        let entry = (group, resolved_if);
        if self.mcast_groups_v6.contains(&entry) {
            return Err(net_errno::EADDRINUSE);
        }
        self.mcast_groups_v6.push(entry);
        Ok(())
    }
    fn drop_ipv6_membership(&mut self, group: [u8; 16], ifindex: u32) -> Result<(), Errno> {
        if group[0] != 0xff {
            return Err(Errno::EINVAL);
        }
        let resolved_if = match ifindex {
            0 => 2,
            1 | 2 => ifindex,
            _ => return Err(Errno::ENODEV),
        };
        let entry = (group, resolved_if);
        let Some(pos) = self.mcast_groups_v6.iter().position(|e| *e == entry) else {
            return Err(net_errno::EADDRNOTAVAIL);
        };
        self.mcast_groups_v6.swap_remove(pos);
        Ok(())
    }
}

/// Disconnect helper constant re-exported for callers.
pub const UDP_DISCONNECT_FAMILY: u16 = AF_UNSPEC;
