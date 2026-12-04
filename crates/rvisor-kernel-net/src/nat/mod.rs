//! Per-sandbox egress port-block NAT (Packages T2 & T10) with RFC 1624 incremental
//! checksum updates, multi-region block coexistence across live moves, ICMP Echo &
//! quoted-header ICMP error translation, dedicated-ingress bypass, and plain-data
//! snapshots.

pub mod guardrail;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use crate::abi::SnapshotError;
use crate::addr::DEFAULT_LOCAL_IPV4;
use crate::buf::{ColumnStore, DirtyColumnPages};
use crate::wire::checksum::{
    rfc1624_update_u16, rfc1624_update_u32, rfc1624_update_udp_u16, rfc1624_update_udp_u32,
};
use crate::wire::icmp::{
    ICMP_HDR_LEN, ICMPV4_DEST_UNREACH, ICMPV4_ECHO_REPLY, ICMPV4_ECHO_REQUEST, ICMPV4_TIME_EXCEEDED,
};
use crate::wire::ip::{IP_PROTO_ICMP, IP_PROTO_TCP, IP_PROTO_UDP, IPV4_HDR_LEN};
use crate::wire::nic::{NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_TX_CSUM, NicFrameMeta};

pub use guardrail::{
    DomainGuardrail, DomainPattern, DomainPolicy, GuardrailStage, GuardrailVerdict,
    MAX_GUARDRAIL_BUFFER_BYTES, PendingTxTake, build_test_tls_client_hello, extract_http_host,
    extract_tls_sni,
};

const NAT_SNAP_MAGIC: [u8; 4] = *b"RVNT";
const NAT_SNAP_VERSION: u32 = 1;
const NAT_ENTRY_LIVE: u8 = 1 << 0;

/// Assigned egress port block grant for one region, matching
/// `rvisor_protocol::PlacementRecord::egress_block: u64` layout
/// `(ipv4_be << 32) | (block_index << 16) | port_count`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct EgressPortBlock {
    pub region_id: u16,
    pub public_ipv4: Ipv4Addr,
    pub block_index: u16,
    pub port_base: u16,
    pub port_len: u16,
    /// `true` for the current placement region's block(s); `false` for drained old-region
    /// blocks kept alive strictly for existing flows after a live cross-region move.
    pub active_for_new_flows: bool,
}

impl EgressPortBlock {
    pub const fn new(region_id: u16, public_ipv4: Ipv4Addr, port_base: u16, port_len: u16) -> Self {
        Self {
            region_id,
            public_ipv4,
            block_index: 0,
            port_base,
            port_len,
            active_for_new_flows: true,
        }
    }

    /// Pack `(public_ipv4, block_index, port_len)` into `PlacementRecord::egress_block: u64`.
    #[inline]
    pub const fn to_placement_u64(&self) -> u64 {
        let ip_bits = u32::from_be_bytes(self.public_ipv4.octets()) as u64;
        (ip_bits << 32) | ((self.block_index as u64) << 16) | (self.port_len as u64)
    }

    /// Unpack `PlacementRecord::egress_block: u64` into an [`EgressPortBlock`] given the
    /// pool's base port (`pool_port_start`, e.g., `1024`).
    #[inline]
    pub const fn from_placement_u64(raw: u64, region_id: u16, pool_port_start: u16) -> Self {
        let public_ipv4 = Ipv4Addr::from_bits((raw >> 32) as u32);
        let block_index = ((raw >> 16) & 0xffff) as u16;
        let port_len = (raw & 0xffff) as u16;
        let port_base = pool_port_start.wrapping_add(block_index.wrapping_mul(port_len));
        Self {
            region_id,
            public_ipv4,
            block_index,
            port_base,
            port_len,
            active_for_new_flows: true,
        }
    }

    #[inline]
    pub const fn contains(&self, ip: Ipv4Addr, port: u16) -> bool {
        if self.port_len == 0 {
            return false;
        }
        let a = u32::from_be_bytes(self.public_ipv4.octets());
        let b = u32::from_be_bytes(ip.octets());
        if a != b {
            return false;
        }
        port >= self.port_base && (port as u32) < (self.port_base as u32 + self.port_len as u32)
    }
}

/// Fixed 64-byte plain-data NAT mapping row (never straddles 4 KiB pages).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NatEntryRow {
    pub proto: u8,
    pub flags: u8,
    pub region_id: u16,
    pub local_port: u16,
    pub mapped_port: u16,
    pub remote_port: u16,
    pub block_slot: u16,
    pub local_ip: [u8; 4],
    pub public_ip: [u8; 4],
    pub remote_ip: [u8; 4],
    pub last_seen_us: u64,
    pub pkts_out: u64,
    pub pkts_in: u64,
    pub bytes_out: u64,
    pub bytes_in: u64,
}

impl NatEntryRow {
    pub const SIZE: usize = 64;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0] = self.proto;
        dst[1] = self.flags;
        dst[2..4].copy_from_slice(&self.region_id.to_le_bytes());
        dst[4..6].copy_from_slice(&self.local_port.to_le_bytes());
        dst[6..8].copy_from_slice(&self.mapped_port.to_le_bytes());
        dst[8..10].copy_from_slice(&self.remote_port.to_le_bytes());
        dst[10..12].copy_from_slice(&self.block_slot.to_le_bytes());
        dst[12..16].copy_from_slice(&self.local_ip);
        dst[16..20].copy_from_slice(&self.public_ip);
        dst[20..24].copy_from_slice(&self.remote_ip);
        dst[24..32].copy_from_slice(&self.last_seen_us.to_le_bytes());
        dst[32..40].copy_from_slice(&self.pkts_out.to_le_bytes());
        dst[40..48].copy_from_slice(&self.pkts_in.to_le_bytes());
        dst[48..56].copy_from_slice(&self.bytes_out.to_le_bytes());
        dst[56..64].copy_from_slice(&self.bytes_in.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Self {
        Self {
            proto: src[0],
            flags: src[1],
            region_id: u16::from_le_bytes([src[2], src[3]]),
            local_port: u16::from_le_bytes([src[4], src[5]]),
            mapped_port: u16::from_le_bytes([src[6], src[7]]),
            remote_port: u16::from_le_bytes([src[8], src[9]]),
            block_slot: u16::from_le_bytes([src[10], src[11]]),
            local_ip: src[12..16].try_into().unwrap(),
            public_ip: src[16..20].try_into().unwrap(),
            remote_ip: src[20..24].try_into().unwrap(),
            last_seen_us: u64::from_le_bytes(src[24..32].try_into().unwrap()),
            pkts_out: u64::from_le_bytes(src[32..40].try_into().unwrap()),
            pkts_in: u64::from_le_bytes(src[40..48].try_into().unwrap()),
            bytes_out: u64::from_le_bytes(src[48..56].try_into().unwrap()),
            bytes_in: u64::from_le_bytes(src[56..64].try_into().unwrap()),
        }
    }
}

/// Outcome of NAT translation on a frame.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NatOutcome {
    /// Translated in place (carrying mapped `(public_ip, mapped_port)` and owning `region_id`).
    Translated {
        region_id: u16,
        public_ip: Ipv4Addr,
        mapped_port: u16,
    },
    /// Frame bypassed NAT (IPv6, loopback, dedicated ingress, or non-local IPv4).
    Bypassed,
    /// Outbound NAT port block exhausted (no free mapped port available).
    NoAvailablePort,
    /// Inbound external packet did not match any active NAT mapping.
    NoMapping,
    /// Malformed IPv4 / L4 frame.
    Malformed,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct OutboundKey {
    proto: u8,
    local_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct InboundKey {
    proto: u8,
    public_ip: [u8; 4],
    mapped_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
}

/// Plain-data serializable snapshot of [`NatTable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NatTableSnapshot {
    pub local_ipv4: Ipv4Addr,
    pub blocks: Vec<EgressPortBlock>,
    pub dedicated_ingress_ips: Vec<IpAddr>,
    pub next_slot: u32,
    pub entries: DirtyColumnPages,
}

impl NatTableSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256 + self.entries.data.len());
        out.extend_from_slice(&NAT_SNAP_MAGIC);
        out.extend_from_slice(&NAT_SNAP_VERSION.to_le_bytes());
        out.extend_from_slice(&self.local_ipv4.octets());
        out.extend_from_slice(&self.next_slot.to_le_bytes());

        out.extend_from_slice(&(self.blocks.len() as u32).to_le_bytes());
        for b in &self.blocks {
            out.extend_from_slice(&b.region_id.to_le_bytes());
            out.extend_from_slice(&b.public_ipv4.octets());
            out.extend_from_slice(&b.block_index.to_le_bytes());
            out.extend_from_slice(&b.port_base.to_le_bytes());
            out.extend_from_slice(&b.port_len.to_le_bytes());
            out.push(u8::from(b.active_for_new_flows));
        }

        out.extend_from_slice(&(self.dedicated_ingress_ips.len() as u32).to_le_bytes());
        for ip in &self.dedicated_ingress_ips {
            match ip {
                IpAddr::V4(v4) => {
                    out.push(4);
                    out.extend_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    out.push(6);
                    out.extend_from_slice(&v6.octets());
                }
            }
        }

        out.extend_from_slice(&(self.entries.live_rows as u32).to_le_bytes());
        out.extend_from_slice(&(self.entries.total_pages as u32).to_le_bytes());
        out.extend_from_slice(&(self.entries.page_indices.len() as u32).to_le_bytes());
        for &p in &self.entries.page_indices {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out.extend_from_slice(&(self.entries.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.entries.data);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut pos = 0usize;
        let read_exact = |pos: &mut usize, n: usize| -> Result<&[u8], SnapshotError> {
            if *pos + n > bytes.len() {
                return Err(SnapshotError::UnexpectedEof);
            }
            let s = &bytes[*pos..*pos + n];
            *pos += n;
            Ok(s)
        };
        if read_exact(&mut pos, 4)? != NAT_SNAP_MAGIC {
            return Err(SnapshotError::BadMagic);
        }
        let ver = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap());
        if ver != NAT_SNAP_VERSION {
            return Err(SnapshotError::UnsupportedVersion(ver));
        }
        let local_ipv4 = Ipv4Addr::from(<[u8; 4]>::try_from(read_exact(&mut pos, 4)?).unwrap());
        let next_slot = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap());

        let block_cnt = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let mut blocks = Vec::with_capacity(block_cnt.min(64));
        for _ in 0..block_cnt {
            let region_id = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
            let public_ipv4 =
                Ipv4Addr::from(<[u8; 4]>::try_from(read_exact(&mut pos, 4)?).unwrap());
            let block_index = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
            let port_base = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
            let port_len = u16::from_le_bytes(read_exact(&mut pos, 2)?.try_into().unwrap());
            let active_for_new_flows = read_exact(&mut pos, 1)?[0] != 0;
            blocks.push(EgressPortBlock {
                region_id,
                public_ipv4,
                block_index,
                port_base,
                port_len,
                active_for_new_flows,
            });
        }

        let ded_cnt = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let mut dedicated_ingress_ips = Vec::with_capacity(ded_cnt.min(64));
        for _ in 0..ded_cnt {
            match read_exact(&mut pos, 1)?[0] {
                4 => {
                    let o: [u8; 4] = read_exact(&mut pos, 4)?.try_into().unwrap();
                    dedicated_ingress_ips.push(IpAddr::V4(Ipv4Addr::from(o)));
                }
                6 => {
                    let o: [u8; 16] = read_exact(&mut pos, 16)?.try_into().unwrap();
                    dedicated_ingress_ips.push(IpAddr::V6(std::net::Ipv6Addr::from(o)));
                }
                _ => return Err(SnapshotError::InvalidData("invalid dedicated IP tag")),
            }
        }

        let live_rows = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let total_pages = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let pi_cnt = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let mut page_indices = Vec::with_capacity(pi_cnt.min(4096));
        for _ in 0..pi_cnt {
            page_indices.push(u32::from_le_bytes(
                read_exact(&mut pos, 4)?.try_into().unwrap(),
            ));
        }
        let data_len = u32::from_le_bytes(read_exact(&mut pos, 4)?.try_into().unwrap()) as usize;
        let data = read_exact(&mut pos, data_len)?.to_vec();

        Ok(Self {
            local_ipv4,
            blocks,
            dedicated_ingress_ips,
            next_slot,
            entries: DirtyColumnPages {
                live_rows,
                total_pages,
                page_indices,
                data,
            },
        })
    }
}

/// Columnar per-sandbox egress port-block NAT table.
pub struct NatTable {
    local_ipv4: Ipv4Addr,
    blocks: Vec<EgressPortBlock>,
    block_cursors: Vec<u16>,
    dedicated_ingress_ips: Vec<IpAddr>,
    entries: ColumnStore<{ NatEntryRow::SIZE }>,
    outbound_index: HashMap<OutboundKey, u32>,
    inbound_index: HashMap<InboundKey, u32>,
    /// Tracks which `(proto, public_ip, mapped_port)` slots are currently in use (for 3-tuple uniqueness per peer).
    free_slots: Vec<u32>,
    next_slot: u32,
}

impl Default for NatTable {
    fn default() -> Self {
        Self::new(DEFAULT_LOCAL_IPV4)
    }
}

impl NatTable {
    pub fn new(local_ipv4: Ipv4Addr) -> Self {
        Self {
            local_ipv4,
            blocks: Vec::new(),
            block_cursors: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            entries: ColumnStore::with_capacity(64),
            outbound_index: HashMap::new(),
            inbound_index: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
        }
    }

    pub fn local_ipv4(&self) -> Ipv4Addr {
        self.local_ipv4
    }

    pub fn blocks(&self) -> &[EgressPortBlock] {
        &self.blocks
    }

    pub fn active_mapping_count(&self) -> usize {
        self.outbound_index.len()
    }

    /// Add an egress port block (kept active for new flows alongside existing active blocks in same region).
    pub fn add_egress_block(&mut self, block: EgressPortBlock) {
        self.blocks.push(block);
        self.block_cursors.push(0);
    }

    /// Live cross-region move helper: demotes all existing blocks to `active_for_new_flows = false`
    /// (so existing flows keep working seamlessly!) and activates `new_block` for all new outbound flows.
    pub fn activate_new_region_block(&mut self, mut new_block: EgressPortBlock) {
        for b in &mut self.blocks {
            b.active_for_new_flows = false;
        }
        new_block.active_for_new_flows = true;
        self.blocks.push(new_block);
        self.block_cursors.push(0);
    }

    /// Register a dedicated public ingress IP that bypasses egress NAT on both inbound & outbound replies.
    pub fn add_dedicated_ingress_ip(&mut self, ip: IpAddr) {
        if !self.dedicated_ingress_ips.contains(&ip) {
            self.dedicated_ingress_ips.push(ip);
        }
    }

    pub fn is_dedicated_ingress_ip(&self, ip: IpAddr) -> bool {
        self.dedicated_ingress_ips.contains(&ip)
    }

    /// Translate an outbound packet from `(local_ipv4, local_port/echo_id)` to
    /// `(public_ipv4, mapped_port/mapped_id)` in place using RFC 1624 incremental checksum updates.
    pub fn translate_outbound(
        &mut self,
        frame: &mut [u8],
        meta: &mut NicFrameMeta,
        now_us: u64,
    ) -> NatOutcome {
        if meta.has_flag(NIC_FLAG_DEDICATED_INGRESS) {
            return NatOutcome::Bypassed;
        }
        if frame.len() < IPV4_HDR_LEN || (frame[0] >> 4) != 4 {
            return NatOutcome::Bypassed;
        }
        let ihl = ((frame[0] & 0x0f) as usize) * 4;
        if ihl < IPV4_HDR_LEN || frame.len() < ihl + 8 {
            return NatOutcome::Malformed;
        }
        let src_bytes: [u8; 4] = frame[12..16].try_into().unwrap();
        let src_v4 = Ipv4Addr::from(src_bytes);
        if self.is_dedicated_ingress_ip(IpAddr::V4(src_v4)) {
            meta.flags |= NIC_FLAG_DEDICATED_INGRESS;
            return NatOutcome::Bypassed;
        }
        let dst_bytes: [u8; 4] = frame[16..20].try_into().unwrap();
        if src_v4 != self.local_ipv4 || dst_bytes[0] == 127 {
            return NatOutcome::Bypassed;
        }
        if self.blocks.is_empty() {
            return NatOutcome::NoAvailablePort;
        }

        let proto = frame[9];
        let (local_port, remote_port) = match proto {
            IP_PROTO_TCP if frame.len() >= ihl + 20 => (
                u16::from_be_bytes([frame[ihl], frame[ihl + 1]]),
                u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]),
            ),
            IP_PROTO_UDP => (
                u16::from_be_bytes([frame[ihl], frame[ihl + 1]]),
                u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]),
            ),
            IP_PROTO_ICMP if frame[ihl] == ICMPV4_ECHO_REQUEST => {
                (u16::from_be_bytes([frame[ihl + 4], frame[ihl + 5]]), 0)
            }
            _ => return NatOutcome::Bypassed,
        };

        let out_key = OutboundKey {
            proto,
            local_port,
            remote_ip: dst_bytes,
            remote_port,
        };

        let slot = if let Some(&existing_slot) = self.outbound_index.get(&out_key) {
            existing_slot
        } else {
            let Some((block_slot, public_ip, mapped_port, region_id)) =
                self.allocate_port(proto, dst_bytes, remote_port)
            else {
                return NatOutcome::NoAvailablePort;
            };
            self.insert_mapping(
                proto,
                region_id,
                block_slot,
                local_port,
                mapped_port,
                src_bytes,
                public_ip.octets(),
                dst_bytes,
                remote_port,
                now_us,
            )
        };

        let mut row = NatEntryRow::decode(self.entries.row_bytes(slot as usize));
        row.last_seen_us = now_us;
        row.pkts_out += 1;
        row.bytes_out += frame.len() as u64;
        row.encode(self.entries.row_bytes_mut(slot as usize));

        let old_ip = u32::from_be_bytes(src_bytes);
        let new_ip = u32::from_be_bytes(row.public_ip);
        let mapped_port = row.mapped_port;
        let tx_csum_offload = meta.has_flag(NIC_FLAG_TX_CSUM);

        // Rewrite IPv4 src IP & incrementally update IPv4 header checksum (RFC 1624).
        frame[12..16].copy_from_slice(&row.public_ip);
        if !tx_csum_offload {
            let old_ip_csum = u16::from_be_bytes([frame[10], frame[11]]);
            let new_ip_csum = rfc1624_update_u32(old_ip_csum, old_ip, new_ip);
            frame[10..12].copy_from_slice(&new_ip_csum.to_be_bytes());
        }

        // Rewrite L4 source port / ICMP Echo ID & incrementally update L4 checksum (RFC 1624).
        match proto {
            IP_PROTO_TCP => {
                frame[ihl..ihl + 2].copy_from_slice(&mapped_port.to_be_bytes());
                if !tx_csum_offload {
                    let old_c = u16::from_be_bytes([frame[ihl + 16], frame[ihl + 17]]);
                    let c1 = rfc1624_update_u32(old_c, old_ip, new_ip);
                    let c2 = rfc1624_update_u16(c1, local_port, mapped_port);
                    frame[ihl + 16..ihl + 18].copy_from_slice(&c2.to_be_bytes());
                }
            }
            IP_PROTO_UDP => {
                frame[ihl..ihl + 2].copy_from_slice(&mapped_port.to_be_bytes());
                if !tx_csum_offload {
                    let old_c = u16::from_be_bytes([frame[ihl + 6], frame[ihl + 7]]);
                    let c1 = rfc1624_update_udp_u32(old_c, old_ip, new_ip);
                    let c2 = rfc1624_update_udp_u16(c1, local_port, mapped_port);
                    frame[ihl + 6..ihl + 8].copy_from_slice(&c2.to_be_bytes());
                }
            }
            IP_PROTO_ICMP => {
                // ICMPv4 checksum has NO pseudo-header -> only Echo ID changes!
                frame[ihl + 4..ihl + 6].copy_from_slice(&mapped_port.to_be_bytes());
                if !tx_csum_offload {
                    let old_c = u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]);
                    let new_c = rfc1624_update_u16(old_c, local_port, mapped_port);
                    frame[ihl + 2..ihl + 4].copy_from_slice(&new_c.to_be_bytes());
                }
            }
            _ => {}
        }

        NatOutcome::Translated {
            region_id: row.region_id,
            public_ip: Ipv4Addr::from(row.public_ip),
            mapped_port,
        }
    }

    /// Reverse-translate an inbound packet from `(public_ipv4, mapped_port/echo_id)` back to
    /// `(local_ipv4, local_port/echo_id)` in place, including ICMPv4 quoted-header errors!
    pub fn translate_inbound(
        &mut self,
        frame: &mut [u8],
        meta: &NicFrameMeta,
        now_us: u64,
    ) -> NatOutcome {
        if meta.has_flag(NIC_FLAG_DEDICATED_INGRESS) {
            return NatOutcome::Bypassed;
        }
        if frame.len() < IPV4_HDR_LEN || (frame[0] >> 4) != 4 {
            return NatOutcome::Bypassed;
        }
        let ihl = ((frame[0] & 0x0f) as usize) * 4;
        if ihl < IPV4_HDR_LEN || frame.len() < ihl + 8 {
            return NatOutcome::Malformed;
        }
        let src_bytes: [u8; 4] = frame[12..16].try_into().unwrap();
        let dst_bytes: [u8; 4] = frame[16..20].try_into().unwrap();
        let dst_v4 = Ipv4Addr::from(dst_bytes);

        if self.is_dedicated_ingress_ip(IpAddr::V4(dst_v4))
            || dst_v4 == self.local_ipv4
            || dst_bytes[0] == 127
        {
            return NatOutcome::Bypassed;
        }

        let proto = frame[9];

        // Handle ICMPv4 quoted-header errors (Dest Unreachable / Time Exceeded / Frag Needed).
        if proto == IP_PROTO_ICMP
            && matches!(frame[ihl], ICMPV4_DEST_UNREACH | ICMPV4_TIME_EXCEEDED)
        {
            return self.translate_inbound_icmp_error(frame, ihl, dst_bytes, now_us);
        }

        let (mapped_port, remote_port) = match proto {
            IP_PROTO_TCP if frame.len() >= ihl + 20 => (
                u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]),
                u16::from_be_bytes([frame[ihl], frame[ihl + 1]]),
            ),
            IP_PROTO_UDP => (
                u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]),
                u16::from_be_bytes([frame[ihl], frame[ihl + 1]]),
            ),
            IP_PROTO_ICMP if frame[ihl] == ICMPV4_ECHO_REPLY => {
                (u16::from_be_bytes([frame[ihl + 4], frame[ihl + 5]]), 0)
            }
            _ => return NatOutcome::Bypassed,
        };

        let in_key = InboundKey {
            proto,
            public_ip: dst_bytes,
            mapped_port,
            remote_ip: src_bytes,
            remote_port,
        };

        let Some(&slot) = self.inbound_index.get(&in_key) else {
            return NatOutcome::NoMapping;
        };
        let mut row = NatEntryRow::decode(self.entries.row_bytes(slot as usize));
        row.last_seen_us = now_us;
        row.pkts_in += 1;
        row.bytes_in += frame.len() as u64;
        row.encode(self.entries.row_bytes_mut(slot as usize));

        let old_ip = u32::from_be_bytes(dst_bytes);
        let new_ip = u32::from_be_bytes(row.local_ip);
        let local_port = row.local_port;

        // Rewrite IPv4 dst IP & incrementally update IPv4 header checksum.
        frame[16..20].copy_from_slice(&row.local_ip);
        let old_ip_csum = u16::from_be_bytes([frame[10], frame[11]]);
        let new_ip_csum = rfc1624_update_u32(old_ip_csum, old_ip, new_ip);
        frame[10..12].copy_from_slice(&new_ip_csum.to_be_bytes());

        // Rewrite L4 dst port / ICMP Echo ID & incrementally update L4 checksum.
        match proto {
            IP_PROTO_TCP => {
                frame[ihl + 2..ihl + 4].copy_from_slice(&local_port.to_be_bytes());
                let old_c = u16::from_be_bytes([frame[ihl + 16], frame[ihl + 17]]);
                let c1 = rfc1624_update_u32(old_c, old_ip, new_ip);
                let c2 = rfc1624_update_u16(c1, mapped_port, local_port);
                frame[ihl + 16..ihl + 18].copy_from_slice(&c2.to_be_bytes());
            }
            IP_PROTO_UDP => {
                frame[ihl + 2..ihl + 4].copy_from_slice(&local_port.to_be_bytes());
                let old_c = u16::from_be_bytes([frame[ihl + 6], frame[ihl + 7]]);
                let c1 = rfc1624_update_udp_u32(old_c, old_ip, new_ip);
                let c2 = rfc1624_update_udp_u16(c1, mapped_port, local_port);
                frame[ihl + 6..ihl + 8].copy_from_slice(&c2.to_be_bytes());
            }
            IP_PROTO_ICMP => {
                frame[ihl + 4..ihl + 6].copy_from_slice(&local_port.to_be_bytes());
                let old_c = u16::from_be_bytes([frame[ihl + 2], frame[ihl + 3]]);
                let new_c = rfc1624_update_u16(old_c, mapped_port, local_port);
                frame[ihl + 2..ihl + 4].copy_from_slice(&new_c.to_be_bytes());
            }
            _ => {}
        }

        NatOutcome::Translated {
            region_id: row.region_id,
            public_ip: dst_v4,
            mapped_port,
        }
    }

    fn translate_inbound_icmp_error(
        &mut self,
        frame: &mut [u8],
        outer_ihl: usize,
        outer_dst_bytes: [u8; 4],
        now_us: u64,
    ) -> NatOutcome {
        let q_off = outer_ihl + ICMP_HDR_LEN;
        if frame.len() < q_off + IPV4_HDR_LEN + 8 || (frame[q_off] >> 4) != 4 {
            return NatOutcome::Malformed;
        }
        let inner_ihl = ((frame[q_off] & 0x0f) as usize) * 4;
        if inner_ihl < IPV4_HDR_LEN || frame.len() < q_off + inner_ihl + 8 {
            return NatOutcome::Malformed;
        }

        let inner_proto = frame[q_off + 9];
        let inner_src: [u8; 4] = frame[q_off + 12..q_off + 16].try_into().unwrap();
        let inner_dst: [u8; 4] = frame[q_off + 16..q_off + 20].try_into().unwrap();
        let l4_off = q_off + inner_ihl;

        let (mapped_port, remote_port) = match inner_proto {
            IP_PROTO_TCP | IP_PROTO_UDP => (
                u16::from_be_bytes([frame[l4_off], frame[l4_off + 1]]),
                u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]),
            ),
            IP_PROTO_ICMP => (
                u16::from_be_bytes([frame[l4_off + 4], frame[l4_off + 5]]),
                0,
            ),
            _ => return NatOutcome::NoMapping,
        };

        let in_key = InboundKey {
            proto: inner_proto,
            public_ip: inner_src,
            mapped_port,
            remote_ip: inner_dst,
            remote_port,
        };
        let Some(&slot) = self.inbound_index.get(&in_key) else {
            return NatOutcome::NoMapping;
        };
        let mut row = NatEntryRow::decode(self.entries.row_bytes(slot as usize));
        row.last_seen_us = now_us;
        row.pkts_in += 1;
        row.bytes_in += frame.len() as u64;
        row.encode(self.entries.row_bytes_mut(slot as usize));

        let old_outer_dst = u32::from_be_bytes(outer_dst_bytes);
        let new_local_ip = u32::from_be_bytes(row.local_ip);
        let old_inner_src = u32::from_be_bytes(inner_src);
        let local_port = row.local_port;

        // 1. Rewrite outer IPv4 dst & outer IPv4 header checksum.
        frame[16..20].copy_from_slice(&row.local_ip);
        let old_outer_csum = u16::from_be_bytes([frame[10], frame[11]]);
        let new_outer_csum = rfc1624_update_u32(old_outer_csum, old_outer_dst, new_local_ip);
        frame[10..12].copy_from_slice(&new_outer_csum.to_be_bytes());

        // 2. Track outer ICMP checksum changes incrementally as we mutate quoted payload!
        let mut icmp_csum = u16::from_be_bytes([frame[outer_ihl + 2], frame[outer_ihl + 3]]);

        // 2a. Rewrite inner quoted IPv4 src + inner IPv4 header checksum.
        let old_inner_ip_csum = u16::from_be_bytes([frame[q_off + 10], frame[q_off + 11]]);
        let new_inner_ip_csum = rfc1624_update_u32(old_inner_ip_csum, old_inner_src, new_local_ip);
        frame[q_off + 12..q_off + 16].copy_from_slice(&row.local_ip);
        frame[q_off + 10..q_off + 12].copy_from_slice(&new_inner_ip_csum.to_be_bytes());
        icmp_csum = rfc1624_update_u32(icmp_csum, old_inner_src, new_local_ip);
        icmp_csum = rfc1624_update_u16(icmp_csum, old_inner_ip_csum, new_inner_ip_csum);

        // 2b. Rewrite inner quoted L4 src port / Echo ID (and inner UDP csum if present).
        match inner_proto {
            IP_PROTO_TCP => {
                frame[l4_off..l4_off + 2].copy_from_slice(&local_port.to_be_bytes());
                icmp_csum = rfc1624_update_u16(icmp_csum, mapped_port, local_port);
            }
            IP_PROTO_UDP => {
                frame[l4_off..l4_off + 2].copy_from_slice(&local_port.to_be_bytes());
                icmp_csum = rfc1624_update_u16(icmp_csum, mapped_port, local_port);
                let old_udp_c = u16::from_be_bytes([frame[l4_off + 6], frame[l4_off + 7]]);
                if old_udp_c != 0 {
                    let c1 = rfc1624_update_udp_u32(old_udp_c, old_inner_src, new_local_ip);
                    let new_udp_c = rfc1624_update_udp_u16(c1, mapped_port, local_port);
                    frame[l4_off + 6..l4_off + 8].copy_from_slice(&new_udp_c.to_be_bytes());
                    icmp_csum = rfc1624_update_u16(icmp_csum, old_udp_c, new_udp_c);
                }
            }
            IP_PROTO_ICMP => {
                frame[l4_off + 4..l4_off + 6].copy_from_slice(&local_port.to_be_bytes());
                icmp_csum = rfc1624_update_u16(icmp_csum, mapped_port, local_port);
                let old_inner_icmp_c = u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]);
                let new_inner_icmp_c =
                    rfc1624_update_u16(old_inner_icmp_c, mapped_port, local_port);
                frame[l4_off + 2..l4_off + 4].copy_from_slice(&new_inner_icmp_c.to_be_bytes());
                icmp_csum = rfc1624_update_u16(icmp_csum, old_inner_icmp_c, new_inner_icmp_c);
            }
            _ => {}
        }

        frame[outer_ihl + 2..outer_ihl + 4].copy_from_slice(&icmp_csum.to_be_bytes());

        NatOutcome::Translated {
            region_id: row.region_id,
            public_ip: Ipv4Addr::from(row.public_ip),
            mapped_port,
        }
    }

    fn allocate_port(
        &mut self,
        proto: u8,
        remote_ip: [u8; 4],
        remote_port: u16,
    ) -> Option<(u16, Ipv4Addr, u16, u16)> {
        // Prefer blocks marked `active_for_new_flows == true` (most recent region first).
        for b_idx in (0..self.blocks.len()).rev() {
            let b = self.blocks[b_idx];
            if !b.active_for_new_flows || b.port_len == 0 {
                continue;
            }
            let len = b.port_len as usize;
            let start = self.block_cursors[b_idx] as usize % len;
            for step in 0..len {
                let off = (start + step) % len;
                let port = b.port_base.wrapping_add(off as u16);
                let candidate_key = InboundKey {
                    proto,
                    public_ip: b.public_ipv4.octets(),
                    mapped_port: port,
                    remote_ip,
                    remote_port,
                };
                if !self.inbound_index.contains_key(&candidate_key) {
                    self.block_cursors[b_idx] = ((off + 1) % len) as u16;
                    return Some((b_idx as u16, b.public_ipv4, port, b.region_id));
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_mapping(
        &mut self,
        proto: u8,
        region_id: u16,
        block_slot: u16,
        local_port: u16,
        mapped_port: u16,
        local_ip: [u8; 4],
        public_ip: [u8; 4],
        remote_ip: [u8; 4],
        remote_port: u16,
        now_us: u64,
    ) -> u32 {
        let slot = if let Some(s) = self.free_slots.pop() {
            s
        } else {
            let s = self.next_slot;
            self.next_slot += 1;
            self.entries.ensure_row(s as usize);
            s
        };
        let row = NatEntryRow {
            proto,
            flags: NAT_ENTRY_LIVE,
            region_id,
            local_port,
            mapped_port,
            remote_port,
            block_slot,
            local_ip,
            public_ip,
            remote_ip,
            last_seen_us: now_us,
            pkts_out: 0,
            pkts_in: 0,
            bytes_out: 0,
            bytes_in: 0,
        };
        row.encode(self.entries.row_bytes_mut(slot as usize));
        self.outbound_index.insert(
            OutboundKey {
                proto,
                local_port,
                remote_ip,
                remote_port,
            },
            slot,
        );
        self.inbound_index.insert(
            InboundKey {
                proto,
                public_ip,
                mapped_port,
                remote_ip,
                remote_port,
            },
            slot,
        );
        slot
    }

    /// Expire idle NAT entries older than `idle_timeout_us`.
    pub fn expire_idle(&mut self, now_us: u64, idle_timeout_us: u64) -> usize {
        let mut removed = 0usize;
        for slot in 0..self.next_slot {
            let row = NatEntryRow::decode(self.entries.row_bytes(slot as usize));
            if (row.flags & NAT_ENTRY_LIVE) == 0 {
                continue;
            }
            if now_us.saturating_sub(row.last_seen_us) >= idle_timeout_us {
                self.outbound_index.remove(&OutboundKey {
                    proto: row.proto,
                    local_port: row.local_port,
                    remote_ip: row.remote_ip,
                    remote_port: row.remote_port,
                });
                self.inbound_index.remove(&InboundKey {
                    proto: row.proto,
                    public_ip: row.public_ip,
                    mapped_port: row.mapped_port,
                    remote_ip: row.remote_ip,
                    remote_port: row.remote_port,
                });
                NatEntryRow::default().encode(self.entries.row_bytes_mut(slot as usize));
                self.free_slots.push(slot);
                removed += 1;
            }
        }
        removed
    }

    /// Clear all NAT mappings on sandbox clone (a clone gets a fresh egress block & resets TCP).
    pub fn reset_for_clone(&mut self) {
        self.outbound_index.clear();
        self.inbound_index.clear();
        self.free_slots.clear();
        for slot in 0..self.next_slot {
            NatEntryRow::default().encode(self.entries.row_bytes_mut(slot as usize));
            self.free_slots.push(slot);
        }
    }

    /// Rebase live NAT entry `last_seen_us` timestamps from `src_now_us` to `dst_now_us`
    /// after restoring a snapshot on a host with a different monotonic clock base.
    pub fn rebase_clock(&mut self, src_now_us: u64, dst_now_us: u64) {
        let delta = (dst_now_us as i128) - (src_now_us as i128);
        for slot in 0..self.next_slot {
            let mut row = NatEntryRow::decode(self.entries.row_bytes(slot as usize));
            if (row.flags & NAT_ENTRY_LIVE) == 0 || row.last_seen_us == 0 {
                continue;
            }
            let shifted = (row.last_seen_us as i128) + delta;
            row.last_seen_us = shifted.clamp(1, u64::MAX as i128) as u64;
            row.encode(self.entries.row_bytes_mut(slot as usize));
        }
    }

    pub fn snapshot(&self) -> NatTableSnapshot {
        NatTableSnapshot {
            local_ipv4: self.local_ipv4,
            blocks: self.blocks.clone(),
            dedicated_ingress_ips: self.dedicated_ingress_ips.clone(),
            next_slot: self.next_slot,
            entries: self.entries.snapshot_all_pages(),
        }
    }

    pub fn restore(snap: &NatTableSnapshot) -> Result<Self, SnapshotError> {
        let entries = ColumnStore::restore_from_pages(&snap.entries)?;
        let mut outbound_index = HashMap::new();
        let mut inbound_index = HashMap::new();
        let mut free_slots = Vec::new();
        for slot in 0..snap.next_slot {
            let row = NatEntryRow::decode(entries.row_bytes(slot as usize));
            if (row.flags & NAT_ENTRY_LIVE) != 0 {
                outbound_index.insert(
                    OutboundKey {
                        proto: row.proto,
                        local_port: row.local_port,
                        remote_ip: row.remote_ip,
                        remote_port: row.remote_port,
                    },
                    slot,
                );
                inbound_index.insert(
                    InboundKey {
                        proto: row.proto,
                        public_ip: row.public_ip,
                        mapped_port: row.mapped_port,
                        remote_ip: row.remote_ip,
                        remote_port: row.remote_port,
                    },
                    slot,
                );
            } else {
                free_slots.push(slot);
            }
        }
        Ok(Self {
            local_ipv4: snap.local_ipv4,
            block_cursors: vec![0; snap.blocks.len()],
            blocks: snap.blocks.clone(),
            dedicated_ingress_ips: snap.dedicated_ingress_ips.clone(),
            entries,
            outbound_index,
            inbound_index,
            free_slots,
            next_slot: snap.next_slot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::icmp::{build_icmp_ptb_vec, parse_ip_icmp};
    use crate::wire::ip::IpAddrBytes;
    use crate::wire::nic::ChecksumMode;
    use crate::wire::tcp::{TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp};

    #[test]
    fn nat_tcp_and_icmp_quoted_error_incremental_checksums_valid() {
        let mut nat = NatTable::default();
        let blk = EgressPortBlock::new(1, Ipv4Addr::new(198, 51, 100, 10), 4096, 64);
        nat.add_egress_block(blk);

        let local = IpAddrBytes::from_v4(DEFAULT_LOCAL_IPV4);
        let remote = IpAddrBytes::v4(93, 184, 216, 34);
        let opts = TcpOptions::default();
        let params = TcpTxParams {
            src_ip: &local,
            dst_ip: &remote,
            src_port: 50000,
            dst_port: 443,
            seq: 1000,
            ack: 0,
            flags: TCP_SYN,
            window: 65535,
            ipv4_id: 7,
            ttl: 64,
            dscp_ecn: 0,
            options: &opts,
            csum: ChecksumMode::Software,
        };
        let mut out_pkt = build_ip_tcp_vec(&params, &[]);
        let mut meta = NicFrameMeta::new(0, 0, out_pkt.len() as u32);
        let res = nat.translate_outbound(&mut out_pkt, &mut meta, 1_000);
        let NatOutcome::Translated {
            region_id,
            public_ip,
            mapped_port,
        } = res
        else {
            panic!("expected translated, got {res:?}");
        };
        assert_eq!(region_id, 1);
        assert_eq!(public_ip, Ipv4Addr::new(198, 51, 100, 10));
        assert_eq!(mapped_port, 4096);

        // Verify RFC 1624 updated IPv4 + TCP checksums pass full software verification!
        let parsed_out = parse_ip_tcp(&out_pkt, ChecksumMode::Software)
            .expect("NAT outbound packet must have valid IPv4 & TCP checksums");
        assert_eq!(parsed_out.src_ip, IpAddrBytes::from_v4(public_ip));
        assert_eq!(parsed_out.src_port, 4096);

        // Simulate router sending ICMP Fragmentation Needed quoting `out_pkt` back to `public_ip`!
        let router = IpAddrBytes::v4(203, 0, 113, 1);
        let pub_bytes = IpAddrBytes::from_v4(public_ip);
        let mut icmp_err =
            build_icmp_ptb_vec(&router, &pub_bytes, 1280, &out_pkt, ChecksumMode::Software);
        let in_meta = NicFrameMeta::new(0, 0, icmp_err.len() as u32);
        let in_res = nat.translate_inbound(&mut icmp_err, &in_meta, 2_000);
        assert!(matches!(in_res, NatOutcome::Translated { .. }));

        // Verify outer IPv4 & outer ICMP checksums AND inner quoted src IP/port!
        let parsed_icmp = parse_ip_icmp(&icmp_err, ChecksumMode::Software)
            .expect("NAT inbound ICMP error must have valid IPv4 & ICMP checksums");
        assert_eq!(parsed_icmp.dst_ip, local);
        let (kind, quoted) = parsed_icmp.parse_error().expect("quoted flow");
        assert_eq!(
            kind,
            crate::wire::icmp::IcmpErrorKind::PacketTooBig { mtu: 1280 }
        );
        assert_eq!(quoted.inner_src_ip, local);
        assert_eq!(quoted.inner_src_port, 50000);
        assert_eq!(quoted.inner_dst_ip, remote);
        assert_eq!(quoted.inner_dst_port, 443);
    }
}
