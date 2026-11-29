//! Columnar ICMPv4/ICMPv6 ping sockets (`SOCK_DGRAM` + `IPPROTO_ICMP`/`IPPROTO_ICMPV6`),
//! automatic stack Echo responder, and ICMP error demultiplexer.

use std::collections::VecDeque;
use std::net::Ipv4Addr;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_INET, AF_INET6, DeferredActions, Readiness, SnapshotError, WaitToken, net_errno,
};
use crate::buf::{ColumnStore, DirtyColumnPages};
use crate::wire::icmp::{
    ICMP_HDR_LEN, ICMPV4_ECHO_REQUEST, ICMPV6_ECHO_REQUEST, IcmpErrorKind, ParsedIcmpPacket,
    QuotedFlow, build_icmp_echo_vec, icmp_packet_len, write_ip_icmp_into,
};
use crate::wire::ip::IpAddrBytes;
use crate::wire::nic::{
    ChecksumMode, NIC_FLAG_EGRESS, NIC_FLAG_TX_CSUM, NicFrameMeta, TxFrameSink,
};

/// Linux protocol numbers for unprivileged ping sockets (`SOCK_DGRAM`).
pub const IPPROTO_ICMP: i32 = 1;
pub const IPPROTO_ICMPV6: i32 = 58;

/// Generational handle to an ICMP ping socket row.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct IcmpSocketId {
    pub index: u32,
    pub generation: u32,
}

impl IcmpSocketId {
    #[inline]
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.generation & 1) == 1
    }

    #[inline]
    pub const fn wait_token(self) -> WaitToken {
        WaitToken(
            (0x49u64 << 56)
                | (((self.generation as u64) & 0x00ff_ffff) << 32)
                | (self.index as u64),
        )
    }
}

/// Fixed 32-byte plain-data ICMP ping socket metadata column.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IcmpSockRow {
    pub ip_version: u8,
    pub bound: u8,
    pub ttl: u8,
    pub _pad: u8,
    pub echo_id: u16,
    pub _pad2: u16,
    pub local_ip: [u8; 16],
    pub _reserved: [u32; 2],
}

impl IcmpSockRow {
    pub const SIZE: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.ip_version;
        dst[1] = self.bound;
        dst[2] = self.ttl;
        dst[3] = self._pad;
        dst[4..6].copy_from_slice(&self.echo_id.to_le_bytes());
        dst[6..8].copy_from_slice(&self._pad2.to_le_bytes());
        dst[8..24].copy_from_slice(&self.local_ip);
        dst[24..28].copy_from_slice(&self._reserved[0].to_le_bytes());
        dst[28..32].copy_from_slice(&self._reserved[1].to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        let mut local_ip = [0u8; 16];
        local_ip.copy_from_slice(&src[8..24]);
        Self {
            ip_version: src[0],
            bound: src[1],
            ttl: src[2],
            _pad: src[3],
            echo_id: u16::from_le_bytes([src[4], src[5]]),
            _pad2: u16::from_le_bytes([src[6], src[7]]),
            local_ip,
            _reserved: [
                u32::from_le_bytes(src[24..28].try_into().unwrap()),
                u32::from_le_bytes(src[28..32].try_into().unwrap()),
            ],
        }
    }
}

/// Queued ICMP Echo Reply delivered to a ping socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IcmpRxMessage {
    pub src_ip: IpAddrBytes,
    pub icmp_type: u8,
    pub code: u8,
    pub echo_id: u16,
    pub echo_seq: u16,
    pub payload: Vec<u8>,
}

/// Action returned by [`IcmpEngine::on_icmp_packet`] when an ICMP error must propagate to TCP/UDP.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IcmpIngressAction {
    Handled,
    EchoReplied,
    DeliveredToPingSocket(IcmpSocketId),
    PropagateError {
        kind: IcmpErrorKind,
        quoted: QuotedFlow,
    },
}

/// Snapshot of [`IcmpEngine`].
#[derive(Clone, Debug)]
pub struct IcmpTableSnapshot {
    pub next_slot: u32,
    pub next_echo_id: u16,
    pub auto_echo_reply: bool,
    pub headers: DirtyColumnPages,
    pub rows: DirtyColumnPages,
    pub rx_queues: Vec<(u32, Vec<IcmpRxMessage>)>,
}

/// Columnar ICMPv4/ICMPv6 engine and unprivileged ping-socket table.
pub struct IcmpEngine {
    headers: ColumnStore<4>,
    rows: ColumnStore<{ IcmpSockRow::SIZE }>,
    rx_queues: Vec<VecDeque<IcmpRxMessage>>,
    free_list: Vec<u32>,
    next_slot: u32,
    next_echo_id: u16,
    ipv4_id: u16,
    pub auto_echo_reply: bool,
    checksum: ChecksumMode,
}

impl IcmpEngine {
    pub fn new(cap: usize, checksum: ChecksumMode) -> Self {
        let c = cap.max(16);
        Self {
            headers: ColumnStore::with_capacity(c),
            rows: ColumnStore::with_capacity(c),
            rx_queues: Vec::with_capacity(c),
            free_list: Vec::new(),
            next_slot: 0,
            next_echo_id: 1024,
            ipv4_id: 1,
            auto_echo_reply: true,
            checksum,
        }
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
    pub fn is_live(&self, id: IcmpSocketId) -> bool {
        let idx = id.index as usize;
        id.is_valid() && idx < (self.next_slot as usize) && self.read_gen(idx) == id.generation
    }

    pub fn socket(&mut self, domain: u16) -> Result<IcmpSocketId, Errno> {
        let ip_ver = match domain {
            AF_INET => 4u8,
            AF_INET6 => 6u8,
            _ => return Err(net_errno::EAFNOSUPPORT),
        };
        let idx = if let Some(slot) = self.free_list.pop() {
            slot as usize
        } else {
            let slot = self.next_slot as usize;
            self.next_slot += 1;
            self.headers.ensure_row(slot);
            self.rows.ensure_row(slot);
            self.rx_queues.push(VecDeque::new());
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

        IcmpSockRow {
            ip_version: ip_ver,
            bound: 0,
            ttl: 64,
            _pad: 0,
            echo_id: 0,
            _pad2: 0,
            local_ip: [0; 16],
            _reserved: [0; 2],
        }
        .encode(self.rows.row_bytes_mut(idx));
        self.rx_queues[idx].clear();
        Ok(IcmpSocketId::new(idx as u32, new_gen))
    }

    pub fn bind(
        &mut self,
        id: IcmpSocketId,
        local_ip: IpAddrBytes,
        echo_id: u16,
    ) -> Result<u16, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = IcmpSockRow::decode(self.rows.row_bytes(idx));
        if local_ip.version != row.ip_version {
            return Err(Errno::EINVAL);
        }
        let eid = if echo_id == 0 {
            let e = self.next_echo_id;
            self.next_echo_id = self.next_echo_id.wrapping_add(1).max(1024);
            e
        } else {
            echo_id
        };
        row.local_ip = local_ip.bytes;
        row.echo_id = eid;
        row.bound = 1;
        row.encode(self.rows.row_bytes_mut(idx));
        Ok(eid)
    }

    /// Send an ICMPv4 or ICMPv6 Echo Request from a ping socket.
    #[allow(clippy::too_many_arguments)]
    pub fn send_echo(
        &mut self,
        id: IcmpSocketId,
        dst_ip: IpAddrBytes,
        echo_seq: u16,
        payload: &[u8],
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = IcmpSockRow::decode(self.rows.row_bytes(idx));
        if dst_ip.version != row.ip_version {
            return Err(net_errno::EAFNOSUPPORT);
        }
        if row.bound == 0 {
            let eid = self.next_echo_id;
            self.next_echo_id = self.next_echo_id.wrapping_add(1).max(1024);
            row.echo_id = eid;
            row.bound = 1;
            row.encode(self.rows.row_bytes_mut(idx));
        }
        let src_ip = {
            let b = IpAddrBytes {
                version: row.ip_version,
                bytes: row.local_ip,
            };
            if !b.is_unspecified() {
                b
            } else if dst_ip.version == 4 {
                if dst_ip.is_loopback() {
                    IpAddrBytes::LOOPBACK_V4
                } else {
                    IpAddrBytes::from_v4(default_local_v4)
                }
            } else if dst_ip.is_loopback() {
                IpAddrBytes::LOOPBACK_V6
            } else {
                IpAddrBytes::v6(default_local_v6)
            }
        };

        let icmp_type = if row.ip_version == 4 {
            ICMPV4_ECHO_REQUEST
        } else {
            ICMPV6_ECHO_REQUEST
        };
        let id_b = row.echo_id.to_be_bytes();
        let seq_b = echo_seq.to_be_bytes();
        let rest = [id_b[0], id_b[1], seq_b[0], seq_b[1]];
        let total_len = icmp_packet_len(row.ip_version, payload.len());
        let mut nic_flags = 0u16;
        if self.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        if !(src_ip.is_loopback() && dst_ip.is_loopback()) {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let ipv4_id = self.ipv4_id;
        self.ipv4_id = self.ipv4_id.wrapping_add(1);
        let csum = self.checksum;
        let ttl = if row.ttl == 0 { 64 } else { row.ttl };

        let ok = sink.emit_in_place(frame_meta, total_len, |buf| {
            write_ip_icmp_into(
                buf, &src_ip, &dst_ip, icmp_type, 0, rest, ipv4_id, ttl, payload, csum,
            );
        });
        if !ok {
            return Err(Errno::EAGAIN);
        }
        Ok(ICMP_HDR_LEN + payload.len())
    }

    pub fn recv_echo(&mut self, id: IcmpSocketId) -> Result<IcmpRxMessage, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        self.rx_queues[id.index as usize]
            .pop_front()
            .ok_or(Errno::EAGAIN)
    }

    /// Return the local bound address and echo identifier of `id` (`getsockname(2)`).
    pub fn getsockname(&self, id: IcmpSocketId) -> Result<crate::tcp::SocketAddr, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let row = IcmpSockRow::decode(self.rows.row_bytes(id.index as usize));
        Ok(crate::tcp::SocketAddr::new(
            IpAddrBytes {
                version: row.ip_version,
                bytes: row.local_ip,
            },
            row.echo_id,
        ))
    }

    /// Query current Linux `POLL*` readiness flags for `id`.
    pub fn poll_readiness(&self, id: IcmpSocketId) -> Readiness {
        if !self.is_live(id) {
            return Readiness::NVAL;
        }
        let mut r = Readiness::OUT;
        if !self.rx_queues[id.index as usize].is_empty() {
            r |= Readiness::IN;
        }
        r
    }

    /// Size in bytes of the next queued ICMP Echo Reply (`FIONREAD`/`SIOCINQ`).
    pub fn unread_bytes(&self, id: IcmpSocketId) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        Ok(self.rx_queues[id.index as usize]
            .front()
            .map_or(0, |m| ICMP_HDR_LEN + m.payload.len()))
    }

    pub fn close(&mut self, id: IcmpSocketId) -> Result<(), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        self.rx_queues[idx].clear();
        IcmpSockRow::default().encode(self.rows.row_bytes_mut(idx));
        self.write_gen(idx, id.generation.wrapping_add(1));
        self.free_list.push(id.index);
        Ok(())
    }

    /// Process an incoming ICMPv4 or ICMPv6 message:
    /// - Echo Request -> automatically replies when `auto_echo_reply == true`.
    /// - Echo Reply -> delivers to matching ping socket by Echo ID.
    /// - Error (Dest Unreachable / PTB / Time Exceeded) -> returns `PropagateError`.
    pub fn on_icmp_packet(
        &mut self,
        pkt: &ParsedIcmpPacket<'_>,
        sink: &mut impl TxFrameSink,
        actions: &mut DeferredActions,
    ) -> IcmpIngressAction {
        if pkt.is_echo_request() {
            if self.auto_echo_reply {
                let ipv4_id = self.ipv4_id;
                self.ipv4_id = self.ipv4_id.wrapping_add(1);
                let reply = build_icmp_echo_vec(
                    &pkt.dst_ip,
                    &pkt.src_ip,
                    true,
                    pkt.echo_id(),
                    pkt.echo_seq(),
                    ipv4_id,
                    64,
                    pkt.payload,
                    self.checksum,
                );
                let mut nic_flags = 0u16;
                if self.checksum == ChecksumMode::Offloaded {
                    nic_flags |= NIC_FLAG_TX_CSUM;
                }
                if !(pkt.dst_ip.is_loopback() && pkt.src_ip.is_loopback()) {
                    nic_flags |= NIC_FLAG_EGRESS;
                }
                let frame_meta = NicFrameMeta::new(nic_flags, 0, reply.len() as u32);
                sink.emit_in_place(frame_meta, reply.len(), |buf| buf.copy_from_slice(&reply));
                return IcmpIngressAction::EchoReplied;
            }
            return IcmpIngressAction::Handled;
        }

        if pkt.is_echo_reply() {
            let eid = pkt.echo_id();
            for idx in 0..(self.next_slot as usize) {
                let slot_gen = self.read_gen(idx);
                if (slot_gen & 1) == 0 {
                    continue;
                }
                let row = IcmpSockRow::decode(self.rows.row_bytes(idx));
                if row.ip_version == pkt.ip_version && row.bound != 0 && row.echo_id == eid {
                    if self.rx_queues[idx].len() < 128 {
                        self.rx_queues[idx].push_back(IcmpRxMessage {
                            src_ip: pkt.src_ip,
                            icmp_type: pkt.icmp_type,
                            code: pkt.code,
                            echo_id: eid,
                            echo_seq: pkt.echo_seq(),
                            payload: pkt.payload.to_vec(),
                        });
                    }
                    let id = IcmpSocketId::new(idx as u32, slot_gen);
                    actions.push_wake(id.wait_token(), Readiness::IN);
                    return IcmpIngressAction::DeliveredToPingSocket(id);
                }
            }
            return IcmpIngressAction::Handled;
        }

        if let Some((kind, quoted)) = pkt.parse_error() {
            return IcmpIngressAction::PropagateError { kind, quoted };
        }

        IcmpIngressAction::Handled
    }

    pub fn snapshot(&self) -> IcmpTableSnapshot {
        let mut rx_queues = Vec::new();
        for idx in 0..(self.next_slot as usize) {
            if (self.read_gen(idx) & 1) == 1 && !self.rx_queues[idx].is_empty() {
                rx_queues.push((idx as u32, self.rx_queues[idx].iter().cloned().collect()));
            }
        }
        IcmpTableSnapshot {
            next_slot: self.next_slot,
            next_echo_id: self.next_echo_id,
            auto_echo_reply: self.auto_echo_reply,
            headers: self.headers.snapshot_all_pages(),
            rows: self.rows.snapshot_all_pages(),
            rx_queues,
        }
    }

    pub fn restore(
        snap: &IcmpTableSnapshot,
        checksum: ChecksumMode,
    ) -> Result<Self, SnapshotError> {
        let headers = ColumnStore::restore_from_pages(&snap.headers)?;
        let rows = ColumnStore::restore_from_pages(&snap.rows)?;
        let n = snap.next_slot as usize;
        let mut rx_queues = vec![VecDeque::new(); n];
        let mut free_list = Vec::new();
        for idx in 0..n {
            let g = u32::from_le_bytes(headers.row_bytes(idx).try_into().unwrap());
            if (g & 1) == 0 {
                free_list.push(idx as u32);
            }
        }
        for (slot, q) in &snap.rx_queues {
            if (*slot as usize) < n {
                rx_queues[*slot as usize] = q.iter().cloned().collect();
            }
        }
        Ok(Self {
            headers,
            rows,
            rx_queues,
            free_list,
            next_slot: snap.next_slot,
            next_echo_id: snap.next_echo_id,
            ipv4_id: 1,
            auto_echo_reply: snap.auto_echo_reply,
            checksum,
        })
    }
}
