//! Columnar plain-data UDP socket table supporting IPv4, IPv6, RFC 3493 dual-stack
//! (`IPV6_V6ONLY` on/off), `SO_REUSEADDR`/`SO_REUSEPORT`, ephemeral port allocation,
//! ICMP error delivery to connected sockets, and deterministic snapshots.

mod io;
mod snapshot;

use std::collections::VecDeque;
use std::net::Ipv4Addr;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_INET, AF_INET6, AF_UNSPEC, DeferredActions, IPPROTO_UDP, MsgFlags, PeerCredentials,
    Readiness, SOCK_DGRAM, SnapshotError, WaitToken,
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
            return Err(Errno::EAFNOSUPPORT);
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
            return Err(Errno::EADDRNOTAVAIL);
        }

        let port = if addr.port == 0 {
            match self.alloc_ephemeral_port(&addr.ip) {
                Ok(p) => p,
                Err(_) if (row.flags & UDP_FLAG_REUSEADDR) != 0 => {
                    self.alloc_reusable_ephemeral_port(idx, &row, &addr.ip)?
                }
                Err(_) => return Err(Errno::EADDRINUSE),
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
            return Err(Errno::ENOTCONN);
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
                return Err(Errno::EAFNOSUPPORT);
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
                    return Err(Errno::ENETUNREACH);
                }
                if (row.flags & UDP_FLAG_IMPLICIT_BIND) == 0
                    && let Some(bound) = bound_addr
                    && !bound.is_unspecified()
                    && bound.version == 6
                    && bound.to_v4_mapped().is_none()
                {
                    return Err(Errno::ENETUNREACH);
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
                    return Err(Errno::ENETUNREACH);
                }
                if (row.flags & UDP_FLAG_IMPLICIT_BIND) == 0
                    && let Some(bound) = bound_addr
                    && !bound.is_unspecified()
                    && bound.version == 6
                    && bound.to_v4_mapped().is_none()
                {
                    return Err(Errno::ENETUNREACH);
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
                    return Err(Errno::EAFNOSUPPORT);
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
                    return Err(Errno::EADDRINUSE);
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
        Err(Errno::EADDRNOTAVAIL)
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
        Err(Errno::EADDRINUSE)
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
            return Err(Errno::EADDRINUSE);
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
            return Err(Errno::EADDRNOTAVAIL);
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
            return Err(Errno::EADDRINUSE);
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
            return Err(Errno::EADDRNOTAVAIL);
        };
        self.mcast_groups_v6.swap_remove(pos);
        Ok(())
    }
}

/// Disconnect helper constant re-exported for callers.
pub const UDP_DISCONNECT_FAMILY: u16 = AF_UNSPEC;
