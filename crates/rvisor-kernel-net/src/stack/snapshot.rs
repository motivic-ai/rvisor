//! T8 Network Stack Snapshots (Transient vs Durable), deterministic binary codec,
//! and offline M8 schema upgrades.

use std::collections::VecDeque;

use crate::abi::{SandboxEpoch, SnapshotError};
use crate::buf::{DirtyColumnPages, ExtentRingSnapshot};
use crate::icmp::{IcmpRxMessage, IcmpTableSnapshot};
use crate::iface::InterfaceTableSnapshot;
use crate::nat::{DomainPattern, DomainPolicy, NatTableSnapshot};
use crate::procfs::SysctlConfig;
use crate::sockopt::{Linger, SocketOptions, SocketTimeout};
use crate::tcp::shard::OooSlotSnapshot;
use crate::tcp::{
    CongestionAlgo, ConnHandle, ControlSocketState, NetSchemaVersion, ShardSnapshot, SocketAddr,
    TcpEngineSnapshot,
};
use crate::udp::{UdpRxDatagram, UdpTableSnapshot};
use crate::wire::ip::IpAddrBytes;
use crate::wire::nic::{CapturedFrame, NicFrameMeta};

/// Binary magic header for serialized [`NetStackSnapshot`] payloads (`"RVNS"`).
pub const NET_STACK_SNAPSHOT_MAGIC: [u8; 4] = *b"RVNS";

/// Current wire version for serialized [`NetStackSnapshot`] payloads.
pub const NET_STACK_SNAPSHOT_VERSION: u16 = 1;

/// Snapshot capture mode distinguishing transient live-move / warden-upgrade handovers
/// from durable snapshots written to object storage.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SnapshotMode {
    /// Live move or blue-green warden upgrade: preserves zero-copy CoW extent handles
    /// and permits transient session/TLS metadata alongside tables.
    Transient,
    /// Durable snapshot stored to disk/object store: marks transient secrets stripped
    /// so durable manifests never persist ephemeral TLS traffic secrets or ticket keys.
    Durable,
}

/// Complete plain-data + zero-copy CoW snapshot of a sandbox's [`crate::stack::NetStack`].
#[derive(Clone, Debug)]
pub struct NetStackSnapshot {
    pub mode: SnapshotMode,
    /// Explicitly records whether transient TLS/secret metadata was stripped (`true` for Durable).
    pub transient_secrets_stripped: bool,
    pub schema_version: NetSchemaVersion,
    pub v3_activated: bool,
    pub sandbox_epoch: SandboxEpoch,
    /// Exact batch-boundary virtual NIC RX consumer index (zero double-delivery on resume/upgrade).
    pub rx_consumer_idx: u64,
    /// Monotonic clock value in microseconds on the source host when this snapshot was captured
    /// (`None` for legacy snapshots that did not record a clock base).
    pub clock_base_us: Option<u64>,
    pub iface: InterfaceTableSnapshot,
    pub nat: NatTableSnapshot,
    pub guardrail_policy: DomainPolicy,
    pub sysctl: SysctlConfig,
    pub tcp: TcpEngineSnapshot,
    pub udp: UdpTableSnapshot,
    pub icmp: IcmpTableSnapshot,
    /// Queued, not-yet-drained loopback frames at snapshot time (empty for legacy snapshots).
    pub lo_queue: Vec<CapturedFrame>,
}

impl NetStackSnapshot {
    /// Total dirty column bytes captured across all TCP shards.
    pub fn total_tcp_column_bytes(&self) -> usize {
        self.tcp.shards.iter().map(|s| s.dirty_bytes_copied).sum()
    }

    /// Total zero-copy CoW extent handles captured across all TCP shards.
    pub fn total_extent_refs(&self) -> usize {
        self.tcp
            .shards
            .iter()
            .map(|s| s.extent_refs_snapshotted)
            .sum()
    }

    /// Upgrade an older stored snapshot offline along the M8 schema chain (`V1 -> V2 -> V3`).
    pub fn upgrade_to_latest(&mut self) -> Result<(), SnapshotError> {
        if self.schema_version == NetSchemaVersion::V1 {
            self.schema_version = NetSchemaVersion::V2;
            self.tcp.schema_version = NetSchemaVersion::V2;
            for shard in &mut self.tcp.shards {
                let col = crate::buf::ColumnStore::<{ crate::tcp::EcnTelemetryV2Row::SIZE }>::new_zeroed_for_rows(
                    shard.next_slot as usize,
                );
                shard.ecn_v2 = Some(col.snapshot_all_pages());
                shard.schema_version = NetSchemaVersion::V2;
            }
        }
        if self.schema_version == NetSchemaVersion::V2 {
            self.schema_version = NetSchemaVersion::V3;
            self.v3_activated = true;
            self.tcp.schema_version = NetSchemaVersion::V3;
            self.tcp.v3_activated = true;
            for shard in &mut self.tcp.shards {
                let n = shard.next_slot as usize;
                let hot_col =
                    crate::buf::ColumnStore::<{ crate::tcp::TcpHotRow::SIZE }>::restore_from_pages(
                        &shard.hot,
                    )?;
                let warm_col = crate::buf::ColumnStore::<{ crate::tcp::SackCubicRackRow::SIZE }>::restore_from_pages(&shard.sack_cubic_rack)?;
                let mut v3_col =
                    crate::buf::ColumnStore::<{ crate::tcp::RttNsV3Row::SIZE }>::with_capacity(
                        n.max(1),
                    );
                if n > 0 {
                    v3_col.ensure_row(n - 1);
                }
                for idx in 0..n {
                    let hot = crate::tcp::TcpHotRow::decode(hot_col.row_bytes(idx));
                    let warm = crate::tcp::SackCubicRackRow::decode(warm_col.row_bytes(idx));
                    crate::tcp::RttNsV3Row {
                        srtt_ns: (hot.srtt_us as u64) * 1_000,
                        rttvar_ns: (hot.rttvar_us as u64) * 1_000,
                        min_rtt_ns: (warm.rack_min_rtt_us as u64) * 1_000,
                        rto_ns: (hot.rto_us as u64) * 1_000,
                    }
                    .encode(v3_col.row_bytes_mut(idx));
                }
                shard.rtt_ns_v3 = Some(v3_col.snapshot_all_pages());
                shard.schema_version = NetSchemaVersion::V3;
                shard.v3_activated = true;
            }
        }
        Ok(())
    }

    /// Deterministically encode this [`NetStackSnapshot`] into a versioned binary payload
    /// (`"RVNS"` v1) suitable for zero-copy `SCM_RIGHTS` payload-FD transfer during M8 handover.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        out.extend_from_slice(&NET_STACK_SNAPSHOT_MAGIC);
        out.extend_from_slice(&NET_STACK_SNAPSHOT_VERSION.to_le_bytes());
        out.push(match self.mode {
            SnapshotMode::Transient => 0,
            SnapshotMode::Durable => 1,
        });
        out.push(u8::from(self.transient_secrets_stripped));
        out.push(self.schema_version as u8);
        out.push(u8::from(self.v3_activated));
        out.extend_from_slice(&self.sandbox_epoch.raw().to_le_bytes());
        out.extend_from_slice(&self.rx_consumer_idx.to_le_bytes());

        // 1. Interface table snapshot.
        encode_bytes(&mut out, &self.iface.encode());

        // 2. NAT table snapshot.
        encode_bytes(&mut out, &self.nat.encode());

        // 3. Domain guardrail policy.
        out.push(u8::from(self.guardrail_policy.enabled));
        out.push(u8::from(self.guardrail_policy.default_deny));
        out.extend_from_slice(&(self.guardrail_policy.allowlist.len() as u32).to_le_bytes());
        for p in &self.guardrail_policy.allowlist {
            encode_bytes(&mut out, p.as_str().as_bytes());
        }
        out.extend_from_slice(&(self.guardrail_policy.denylist.len() as u32).to_le_bytes());
        for p in &self.guardrail_policy.denylist {
            encode_bytes(&mut out, p.as_str().as_bytes());
        }

        // 4. Sysctl config.
        encode_sysctl(&mut out, &self.sysctl);

        // 5. TCP engine snapshot.
        encode_tcp_engine(&mut out, &self.tcp);

        // 6. UDP table snapshot.
        encode_udp_table(&mut out, &self.udp);

        // 7. ICMP table snapshot.
        encode_icmp_table(&mut out, &self.icmp);

        // 8. Monotonic clock base (for cross-host TCP timer rebasing).
        match self.clock_base_us {
            None => out.push(0),
            Some(us) => {
                out.push(1);
                out.extend_from_slice(&us.to_le_bytes());
            }
        }

        // 9. Queued loopback frames.
        out.extend_from_slice(&(self.lo_queue.len() as u32).to_le_bytes());
        for frame in &self.lo_queue {
            out.extend_from_slice(&frame.meta.version.to_le_bytes());
            out.extend_from_slice(&frame.meta.flags.to_le_bytes());
            out.extend_from_slice(&frame.meta.gso_mss.to_le_bytes());
            out.extend_from_slice(&frame.meta.payload_len.to_le_bytes());
            encode_bytes(&mut out, &frame.bytes);
        }

        out
    }

    /// Decode a [`NetStackSnapshot`] from a versioned binary payload produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = Reader::new(bytes);
        let magic = r.take_fixed::<4>()?;
        if magic != NET_STACK_SNAPSHOT_MAGIC {
            return Err(SnapshotError::BadMagic);
        }
        let version = r.take_u16()?;
        if version != NET_STACK_SNAPSHOT_VERSION {
            return Err(SnapshotError::UnsupportedVersion(u32::from(version)));
        }
        let mode = match r.take_u8()? {
            0 => SnapshotMode::Transient,
            1 => SnapshotMode::Durable,
            _ => return Err(SnapshotError::InvalidData("invalid SnapshotMode tag")),
        };
        let transient_secrets_stripped = r.take_bool()?;
        let schema_version = NetSchemaVersion::from_u32(u32::from(r.take_u8()?))
            .ok_or(SnapshotError::InvalidData("invalid NetSchemaVersion"))?;
        let v3_activated = r.take_bool()?;
        let sandbox_epoch = SandboxEpoch(r.take_u64()?);
        let rx_consumer_idx = r.take_u64()?;

        let iface_bytes = r.take_bytes()?;
        let iface = InterfaceTableSnapshot::decode(iface_bytes)?;

        let nat_bytes = r.take_bytes()?;
        let nat = NatTableSnapshot::decode(nat_bytes)?;

        let gr_enabled = r.take_bool()?;
        let gr_default_deny = r.take_bool()?;
        let allow_len = r.take_u32()? as usize;
        let mut allowlist = Vec::with_capacity(allow_len.min(1024));
        for _ in 0..allow_len {
            let s = core::str::from_utf8(r.take_bytes()?)
                .map_err(|_| SnapshotError::InvalidData("invalid UTF-8 in guardrail allowlist"))?;
            allowlist.push(DomainPattern::new(s));
        }
        let deny_len = r.take_u32()? as usize;
        let mut denylist = Vec::with_capacity(deny_len.min(1024));
        for _ in 0..deny_len {
            let s = core::str::from_utf8(r.take_bytes()?)
                .map_err(|_| SnapshotError::InvalidData("invalid UTF-8 in guardrail denylist"))?;
            denylist.push(DomainPattern::new(s));
        }
        let guardrail_policy = DomainPolicy {
            enabled: gr_enabled,
            default_deny: gr_default_deny,
            allowlist,
            denylist,
        };

        let sysctl = decode_sysctl(&mut r)?;
        let tcp = decode_tcp_engine(&mut r)?;
        let udp = decode_udp_table(&mut r)?;
        let icmp = decode_icmp_table(&mut r)?;

        let clock_base_us = if r.take_bool()? {
            Some(r.take_u64()?)
        } else {
            None
        };

        let lo_len = r.take_u32()? as usize;
        let mut lo_queue = Vec::with_capacity(lo_len.min(1024));
        for _ in 0..lo_len {
            let version = r.take_u16()?;
            let flags = r.take_u16()?;
            let gso_mss = r.take_u16()?;
            let payload_len = r.take_u32()?;
            let bytes = r.take_bytes()?.to_vec();
            lo_queue.push(CapturedFrame {
                meta: NicFrameMeta {
                    version,
                    flags,
                    gso_mss,
                    payload_len,
                },
                bytes,
            });
        }

        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(
                "trailing bytes in NetStackSnapshot",
            ));
        }

        Ok(Self {
            mode,
            transient_secrets_stripped,
            schema_version,
            v3_activated,
            sandbox_epoch,
            rx_consumer_idx,
            clock_base_us,
            iface,
            nat,
            guardrail_policy,
            sysctl,
            tcp,
            udp,
            icmp,
            lo_queue,
        })
    }
}

// ============================================================================
// Binary Codec Helpers
// ============================================================================

struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn take_fixed<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        if self.buf.len() < N {
            return Err(SnapshotError::UnexpectedEof);
        }
        let (head, rest) = self.buf.split_at(N);
        self.buf = rest;
        let mut out = [0u8; N];
        out.copy_from_slice(head);
        Ok(out)
    }

    fn take_slice(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        if self.buf.len() < len {
            return Err(SnapshotError::UnexpectedEof);
        }
        let (head, rest) = self.buf.split_at(len);
        self.buf = rest;
        Ok(head)
    }

    fn take_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take_fixed::<1>()?[0])
    }

    fn take_bool(&mut self) -> Result<bool, SnapshotError> {
        match self.take_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SnapshotError::InvalidData("invalid bool byte")),
        }
    }

    fn take_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.take_fixed::<2>()?))
    }

    fn take_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.take_fixed::<4>()?))
    }

    fn take_i32(&mut self) -> Result<i32, SnapshotError> {
        Ok(i32::from_le_bytes(self.take_fixed::<4>()?))
    }

    fn take_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.take_fixed::<8>()?))
    }

    fn take_i64(&mut self) -> Result<i64, SnapshotError> {
        Ok(i64::from_le_bytes(self.take_fixed::<8>()?))
    }

    fn take_bytes(&mut self) -> Result<&'a [u8], SnapshotError> {
        let len = self.take_u32()? as usize;
        self.take_slice(len)
    }
}

fn encode_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

fn encode_ip_bytes(out: &mut Vec<u8>, ip: IpAddrBytes) {
    out.push(ip.version);
    out.extend_from_slice(&ip.bytes);
}

fn decode_ip_bytes(r: &mut Reader<'_>) -> Result<IpAddrBytes, SnapshotError> {
    let version = r.take_u8()?;
    let bytes = r.take_fixed::<16>()?;
    Ok(IpAddrBytes { version, bytes })
}

fn encode_conn_handle(out: &mut Vec<u8>, h: ConnHandle) {
    out.extend_from_slice(&h.shard.to_le_bytes());
    out.extend_from_slice(&h.index.to_le_bytes());
    out.extend_from_slice(&h.generation.to_le_bytes());
}

fn decode_conn_handle(r: &mut Reader<'_>) -> Result<ConnHandle, SnapshotError> {
    Ok(ConnHandle {
        shard: r.take_u16()?,
        index: r.take_u32()?,
        generation: r.take_u32()?,
    })
}

fn encode_dirty_pages(out: &mut Vec<u8>, p: &DirtyColumnPages) {
    out.extend_from_slice(&(p.live_rows as u32).to_le_bytes());
    out.extend_from_slice(&(p.total_pages as u32).to_le_bytes());
    out.extend_from_slice(&(p.page_indices.len() as u32).to_le_bytes());
    for &idx in &p.page_indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    encode_bytes(out, &p.data);
}

fn decode_dirty_pages(r: &mut Reader<'_>) -> Result<DirtyColumnPages, SnapshotError> {
    let live_rows = r.take_u32()? as usize;
    let total_pages = r.take_u32()? as usize;
    let idx_count = r.take_u32()? as usize;
    let mut page_indices = Vec::with_capacity(idx_count.min(4096));
    for _ in 0..idx_count {
        page_indices.push(r.take_u32()?);
    }
    let data = r.take_bytes()?.to_vec();
    Ok(DirtyColumnPages {
        live_rows,
        total_pages,
        page_indices,
        data,
    })
}

fn encode_opt_dirty_pages(out: &mut Vec<u8>, p: &Option<DirtyColumnPages>) {
    match p {
        None => out.push(0),
        Some(pages) => {
            out.push(1);
            encode_dirty_pages(out, pages);
        }
    }
}

fn decode_opt_dirty_pages(r: &mut Reader<'_>) -> Result<Option<DirtyColumnPages>, SnapshotError> {
    if r.take_bool()? {
        Ok(Some(decode_dirty_pages(r)?))
    } else {
        Ok(None)
    }
}

fn encode_sysctl(out: &mut Vec<u8>, s: &SysctlConfig) {
    out.extend_from_slice(&s.rmem_max.to_le_bytes());
    out.extend_from_slice(&s.wmem_max.to_le_bytes());
    for v in s.tcp_rmem {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in s.tcp_wmem {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.push(s.tcp_congestion_control as u8);
    out.push(u8::from(s.tcp_sack));
    out.push(u8::from(s.tcp_timestamps));
    out.push(u8::from(s.tcp_window_scaling));
    out.push(u8::from(s.tcp_syncookies));
    out.push(s.tcp_ecn);
    out.extend_from_slice(&s.ip_local_port_range.0.to_le_bytes());
    out.extend_from_slice(&s.ip_local_port_range.1.to_le_bytes());
    out.extend_from_slice(&s.somaxconn.to_le_bytes());
}

fn decode_sysctl(r: &mut Reader<'_>) -> Result<SysctlConfig, SnapshotError> {
    let rmem_max = r.take_u32()?;
    let wmem_max = r.take_u32()?;
    let tcp_rmem = [r.take_u32()?, r.take_u32()?, r.take_u32()?];
    let tcp_wmem = [r.take_u32()?, r.take_u32()?, r.take_u32()?];
    let tcp_congestion_control = CongestionAlgo::from_u8(r.take_u8()?);
    let tcp_sack = r.take_bool()?;
    let tcp_timestamps = r.take_bool()?;
    let tcp_window_scaling = r.take_bool()?;
    let tcp_syncookies = r.take_bool()?;
    let tcp_ecn = r.take_u8()?;
    let port_lo = r.take_u16()?;
    let port_hi = r.take_u16()?;
    let somaxconn = r.take_u32()?;
    Ok(SysctlConfig {
        rmem_max,
        wmem_max,
        tcp_rmem,
        tcp_wmem,
        tcp_congestion_control,
        tcp_sack,
        tcp_timestamps,
        tcp_window_scaling,
        tcp_syncookies,
        tcp_ecn,
        ip_local_port_range: (port_lo, port_hi),
        somaxconn,
    })
}

fn encode_sockopts(out: &mut Vec<u8>, o: &SocketOptions) {
    let flags: u16 = u16::from(o.reuse_addr)
        | (u16::from(o.reuse_port) << 1)
        | (u16::from(o.broadcast) << 2)
        | (u16::from(o.keepalive) << 3)
        | (u16::from(o.passcred) << 4)
        | (u16::from(o.sndbuf_locked) << 5)
        | (u16::from(o.rcvbuf_locked) << 6)
        | (u16::from(o.linger.onoff) << 7)
        | (u16::from(o.tcp_nodelay) << 8)
        | (u16::from(o.tcp_cork) << 9)
        | (u16::from(o.ipv6_v6only) << 10);
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&o.sndbuf.to_le_bytes());
    out.extend_from_slice(&o.rcvbuf.to_le_bytes());
    out.extend_from_slice(&o.linger.linger_secs.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.last_error.to_le_bytes());
    out.extend_from_slice(&o.tcp_keepidle.to_le_bytes());
    out.extend_from_slice(&o.tcp_keepintvl.to_le_bytes());
    out.extend_from_slice(&o.tcp_keepcnt.to_le_bytes());
    out.extend_from_slice(&o.tcp_maxseg.to_le_bytes());
    out.extend_from_slice(&o.tcp_user_timeout.to_le_bytes());
    out.extend_from_slice(&o.ip_ttl.to_le_bytes());
    out.extend_from_slice(&o.ipv6_unicast_hops.to_le_bytes());
}

fn decode_sockopts(r: &mut Reader<'_>) -> Result<SocketOptions, SnapshotError> {
    let flags = r.take_u16()?;
    Ok(SocketOptions {
        reuse_addr: (flags & (1 << 0)) != 0,
        reuse_port: (flags & (1 << 1)) != 0,
        broadcast: (flags & (1 << 2)) != 0,
        keepalive: (flags & (1 << 3)) != 0,
        passcred: (flags & (1 << 4)) != 0,
        sndbuf: r.take_u32()?,
        rcvbuf: r.take_u32()?,
        sndbuf_locked: (flags & (1 << 5)) != 0,
        rcvbuf_locked: (flags & (1 << 6)) != 0,
        linger: Linger {
            onoff: (flags & (1 << 7)) != 0,
            linger_secs: r.take_i32()?,
        },
        rcvtimeo: SocketTimeout {
            tv_sec: r.take_i64()?,
            tv_usec: r.take_i64()?,
        },
        sndtimeo: SocketTimeout {
            tv_sec: r.take_i64()?,
            tv_usec: r.take_i64()?,
        },
        last_error: r.take_i32()?,
        tcp_nodelay: (flags & (1 << 8)) != 0,
        tcp_cork: (flags & (1 << 9)) != 0,
        tcp_keepidle: r.take_i32()?,
        tcp_keepintvl: r.take_i32()?,
        tcp_keepcnt: r.take_i32()?,
        tcp_maxseg: r.take_i32()?,
        tcp_user_timeout: r.take_u32()?,
        ip_ttl: r.take_i32()?,
        ipv6_v6only: (flags & (1 << 10)) != 0,
        ipv6_unicast_hops: r.take_i32()?,
        ..SocketOptions::default()
    })
}

fn encode_tcp_engine(out: &mut Vec<u8>, tcp: &TcpEngineSnapshot) {
    out.extend_from_slice(&(tcp.num_shards as u32).to_le_bytes());
    out.push(tcp.schema_version as u8);
    out.push(u8::from(tcp.v3_activated));
    out.extend_from_slice(&tcp.sandbox_epoch.to_le_bytes());
    out.extend_from_slice(&tcp.next_control_id.to_le_bytes());
    out.extend_from_slice(&tcp.ephemeral_cursor.to_le_bytes());
    out.extend_from_slice(&tcp.port_range.0.to_le_bytes());
    out.extend_from_slice(&tcp.port_range.1.to_le_bytes());
    match tcp.clock_base_us {
        None => out.push(0),
        Some(us) => {
            out.push(1);
            out.extend_from_slice(&us.to_le_bytes());
        }
    }

    out.extend_from_slice(&(tcp.control_sockets.len() as u32).to_le_bytes());
    for c in &tcp.control_sockets {
        out.extend_from_slice(&c.id.to_le_bytes());
        out.push(c.domain);
        match c.bound_ip {
            None => out.push(0),
            Some(ip) => {
                out.push(1);
                encode_ip_bytes(out, ip);
            }
        }
        out.extend_from_slice(&c.bound_port.to_le_bytes());
        out.push(u8::from(c.listening));
        out.push(u8::from(c.any_destination));
        out.push(u8::from(c.shutdown_rd));
        out.extend_from_slice(&c.backlog.to_le_bytes());
        out.extend_from_slice(&c.syn_backlog.to_le_bytes());
        out.extend_from_slice(&(c.accept_queue.len() as u32).to_le_bytes());
        for &h in &c.accept_queue {
            encode_conn_handle(out, h);
        }
        out.extend_from_slice(&(c.syn_children.len() as u32).to_le_bytes());
        for &h in &c.syn_children {
            encode_conn_handle(out, h);
        }
        encode_sockopts(out, &c.sockopts);
        out.push(u8::from(c.quickack));
        out.push(c.cc_algo as u8);
        out.extend_from_slice(&c.defer_accept_secs.to_le_bytes());
        out.push(c.syn_retries);
        out.push(u8::from(c.force_syn_cookies));
        out.extend_from_slice(&c.sandbox_epoch.to_le_bytes());
        match c.promoted {
            None => out.push(0),
            Some(h) => {
                out.push(1);
                encode_conn_handle(out, h);
            }
        }
    }

    out.extend_from_slice(&(tcp.shards.len() as u32).to_le_bytes());
    for s in &tcp.shards {
        out.extend_from_slice(&s.shard_id.to_le_bytes());
        out.push(s.schema_version as u8);
        out.push(u8::from(s.v3_activated));
        out.extend_from_slice(&(s.live_connections as u32).to_le_bytes());
        out.extend_from_slice(&s.next_slot.to_le_bytes());
        out.extend_from_slice(&s.isn_counter.to_le_bytes());
        out.extend_from_slice(&(s.dirty_pages_total as u32).to_le_bytes());
        out.extend_from_slice(&(s.dirty_bytes_copied as u32).to_le_bytes());
        match s.clock_base_us {
            None => out.push(0),
            Some(us) => {
                out.push(1);
                out.extend_from_slice(&us.to_le_bytes());
            }
        }
        encode_dirty_pages(out, &s.headers);
        encode_dirty_pages(out, &s.tuples);
        encode_dirty_pages(out, &s.hot);
        encode_dirty_pages(out, &s.sack_cubic_rack);
        encode_dirty_pages(out, &s.buf_meta);
        encode_dirty_pages(out, &s.timers);
        encode_dirty_pages(out, &s.opts);
        encode_dirty_pages(out, &s.stats);
        encode_opt_dirty_pages(out, &s.ecn_v2);
        encode_opt_dirty_pages(out, &s.rtt_ns_v3);
        out.extend_from_slice(&(s.extent_refs_snapshotted as u32).to_le_bytes());

        out.extend_from_slice(&(s.rx_snapshots.len() as u32).to_le_bytes());
        for (slot, ring) in &s.rx_snapshots {
            out.extend_from_slice(&slot.to_le_bytes());
            out.extend_from_slice(&(ring.capacity as u32).to_le_bytes());
            encode_bytes(out, &ring.to_bytes());
        }
        out.extend_from_slice(&(s.tx_snapshots.len() as u32).to_le_bytes());
        for (slot, ring) in &s.tx_snapshots {
            out.extend_from_slice(&slot.to_le_bytes());
            out.extend_from_slice(&(ring.capacity as u32).to_le_bytes());
            encode_bytes(out, &ring.to_bytes());
        }
        out.extend_from_slice(&(s.ooo_snapshots.len() as u32).to_le_bytes());
        for (slot, segs) in &s.ooo_snapshots {
            out.extend_from_slice(&slot.to_le_bytes());
            out.extend_from_slice(&(segs.len() as u32).to_le_bytes());
            for (seq, payload, has_fin) in segs {
                out.extend_from_slice(&seq.to_le_bytes());
                encode_bytes(out, payload);
                out.push(u8::from(*has_fin));
            }
        }
    }
}

fn decode_tcp_engine(r: &mut Reader<'_>) -> Result<TcpEngineSnapshot, SnapshotError> {
    let num_shards = r.take_u32()? as usize;
    let schema_version = NetSchemaVersion::from_u32(u32::from(r.take_u8()?))
        .ok_or(SnapshotError::InvalidData("invalid tcp schema_version"))?;
    let v3_activated = r.take_bool()?;
    let sandbox_epoch = r.take_u64()?;
    let next_control_id = r.take_u32()?;
    let ephemeral_cursor = r.take_u16()?;
    let port_range = (r.take_u16()?, r.take_u16()?);
    let clock_base_us = if r.take_bool()? {
        Some(r.take_u64()?)
    } else {
        None
    };

    let ctrl_len = r.take_u32()? as usize;
    let mut control_sockets = Vec::with_capacity(ctrl_len.min(1024));
    for _ in 0..ctrl_len {
        let id = r.take_u32()?;
        let domain = r.take_u8()?;
        let bound_ip = if r.take_bool()? {
            Some(decode_ip_bytes(r)?)
        } else {
            None
        };
        let bound_port = r.take_u16()?;
        let listening = r.take_bool()?;
        let any_destination = r.take_bool()?;
        let shutdown_rd = r.take_bool()?;
        let backlog = r.take_u32()?;
        let syn_backlog = r.take_u32()?;
        let accept_len = r.take_u32()? as usize;
        let mut accept_queue = VecDeque::with_capacity(accept_len.min(1024));
        for _ in 0..accept_len {
            accept_queue.push_back(decode_conn_handle(r)?);
        }
        let syn_len = r.take_u32()? as usize;
        let mut syn_children = Vec::with_capacity(syn_len.min(1024));
        for _ in 0..syn_len {
            syn_children.push(decode_conn_handle(r)?);
        }
        let sockopts = decode_sockopts(r)?;
        let quickack = r.take_bool()?;
        let cc_algo = CongestionAlgo::from_u8(r.take_u8()?);
        let defer_accept_secs = r.take_u32()?;
        let syn_retries = r.take_u8()?;
        let force_syn_cookies = r.take_bool()?;
        let c_epoch = r.take_u64()?;
        let promoted = if r.take_bool()? {
            Some(decode_conn_handle(r)?)
        } else {
            None
        };
        control_sockets.push(ControlSocketState {
            id,
            domain,
            bound_ip,
            bound_port,
            listening,
            any_destination,
            shutdown_rd,
            backlog,
            syn_backlog,
            accept_queue,
            syn_children,
            sockopts,
            quickack,
            linger2: 60,
            cc_algo,
            defer_accept_secs,
            syn_retries,
            force_syn_cookies,
            sandbox_epoch: c_epoch,
            promoted,
            inode: 0,
        });
    }

    let shard_len = r.take_u32()? as usize;
    let mut shards = Vec::with_capacity(shard_len.min(64));
    for _ in 0..shard_len {
        let shard_id = r.take_u16()?;
        let s_ver = NetSchemaVersion::from_u32(u32::from(r.take_u8()?))
            .ok_or(SnapshotError::InvalidData("invalid shard schema_version"))?;
        let s_v3 = r.take_bool()?;
        let live_connections = r.take_u32()? as usize;
        let next_slot = r.take_u32()?;
        let isn_counter = r.take_u32()?;
        let dirty_pages_total = r.take_u32()? as usize;
        let dirty_bytes_copied = r.take_u32()? as usize;
        let clock_base_us = if r.take_bool()? {
            Some(r.take_u64()?)
        } else {
            None
        };
        let headers = decode_dirty_pages(r)?;
        let tuples = decode_dirty_pages(r)?;
        let hot = decode_dirty_pages(r)?;
        let sack_cubic_rack = decode_dirty_pages(r)?;
        let buf_meta = decode_dirty_pages(r)?;
        let timers = decode_dirty_pages(r)?;
        let opts = decode_dirty_pages(r)?;
        let stats = decode_dirty_pages(r)?;
        let ecn_v2 = decode_opt_dirty_pages(r)?;
        let rtt_ns_v3 = decode_opt_dirty_pages(r)?;
        let extent_refs_snapshotted = r.take_u32()? as usize;

        let rx_len = r.take_u32()? as usize;
        let mut rx_snapshots = Vec::with_capacity(rx_len.min(1024));
        for _ in 0..rx_len {
            let slot = r.take_u32()?;
            let cap = r.take_u32()? as usize;
            let data = r.take_bytes()?;
            rx_snapshots.push((slot, ExtentRingSnapshot::from_bytes(cap, data)));
        }
        let tx_len = r.take_u32()? as usize;
        let mut tx_snapshots = Vec::with_capacity(tx_len.min(1024));
        for _ in 0..tx_len {
            let slot = r.take_u32()?;
            let cap = r.take_u32()? as usize;
            let data = r.take_bytes()?;
            tx_snapshots.push((slot, ExtentRingSnapshot::from_bytes(cap, data)));
        }
        let ooo_len = r.take_u32()? as usize;
        let mut ooo_snapshots: Vec<OooSlotSnapshot> = Vec::with_capacity(ooo_len.min(1024));
        for _ in 0..ooo_len {
            let slot = r.take_u32()?;
            let seg_len = r.take_u32()? as usize;
            let mut segs = Vec::with_capacity(seg_len.min(256));
            for _ in 0..seg_len {
                let seq = r.take_u32()?;
                let payload = r.take_bytes()?.to_vec();
                let has_fin = r.take_bool()?;
                segs.push((seq, payload, has_fin));
            }
            ooo_snapshots.push((slot, segs));
        }

        shards.push(ShardSnapshot {
            shard_id,
            schema_version: s_ver,
            v3_activated: s_v3,
            live_connections,
            next_slot,
            isn_counter,
            dirty_pages_total,
            dirty_bytes_copied,
            clock_base_us,
            headers,
            tuples,
            hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            opts,
            stats,
            ecn_v2,
            rtt_ns_v3,
            extent_refs_snapshotted,
            rx_snapshots,
            tx_snapshots,
            ooo_snapshots,
        });
    }

    Ok(TcpEngineSnapshot {
        num_shards,
        schema_version,
        v3_activated,
        sandbox_epoch,
        next_control_id,
        ephemeral_cursor,
        port_range,
        clock_base_us,
        control_sockets,
        shards,
    })
}

fn encode_udp_table(out: &mut Vec<u8>, udp: &UdpTableSnapshot) {
    out.extend_from_slice(&udp.next_slot.to_le_bytes());
    out.extend_from_slice(&udp.ephemeral_cursor.to_le_bytes());
    out.extend_from_slice(&udp.port_range.0.to_le_bytes());
    out.extend_from_slice(&udp.port_range.1.to_le_bytes());
    encode_dirty_pages(out, &udp.headers);
    encode_dirty_pages(out, &udp.rows);
    out.extend_from_slice(&(udp.rx_queues.len() as u32).to_le_bytes());
    for (slot, q) in &udp.rx_queues {
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(&(q.len() as u32).to_le_bytes());
        for d in q {
            encode_ip_bytes(out, d.src.ip);
            out.extend_from_slice(&d.src.port.to_le_bytes());
            encode_bytes(out, &d.payload);
        }
    }
}

fn decode_udp_table(r: &mut Reader<'_>) -> Result<UdpTableSnapshot, SnapshotError> {
    let next_slot = r.take_u32()?;
    let ephemeral_cursor = r.take_u16()?;
    let port_range = (r.take_u16()?, r.take_u16()?);
    let headers = decode_dirty_pages(r)?;
    let rows = decode_dirty_pages(r)?;
    let q_len = r.take_u32()? as usize;
    let mut rx_queues = Vec::with_capacity(q_len.min(1024));
    for _ in 0..q_len {
        let slot = r.take_u32()?;
        let d_len = r.take_u32()? as usize;
        let mut q = Vec::with_capacity(d_len.min(256));
        for _ in 0..d_len {
            let ip = decode_ip_bytes(r)?;
            let port = r.take_u16()?;
            let payload = r.take_bytes()?.to_vec();
            q.push(UdpRxDatagram {
                src: SocketAddr { ip, port },
                dst: SocketAddr::new(IpAddrBytes::UNSPEC_V4, 0),
                ttl: 64,
                tos: 0,
                rx_timestamp_us: 0,
                payload,
            });
        }
        rx_queues.push((slot, q));
    }
    Ok(UdpTableSnapshot {
        next_slot,
        ephemeral_cursor,
        port_range,
        headers,
        rows,
        rx_queues,
    })
}

fn encode_icmp_table(out: &mut Vec<u8>, icmp: &IcmpTableSnapshot) {
    out.extend_from_slice(&icmp.next_slot.to_le_bytes());
    out.extend_from_slice(&icmp.next_echo_id.to_le_bytes());
    out.push(u8::from(icmp.auto_echo_reply));
    encode_dirty_pages(out, &icmp.headers);
    encode_dirty_pages(out, &icmp.rows);
    out.extend_from_slice(&(icmp.rx_queues.len() as u32).to_le_bytes());
    for (slot, q) in &icmp.rx_queues {
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(&(q.len() as u32).to_le_bytes());
        for m in q {
            encode_ip_bytes(out, m.src_ip);
            out.push(m.icmp_type);
            out.push(m.code);
            out.extend_from_slice(&m.echo_id.to_le_bytes());
            out.extend_from_slice(&m.echo_seq.to_le_bytes());
            encode_bytes(out, &m.payload);
        }
    }
}

fn decode_icmp_table(r: &mut Reader<'_>) -> Result<IcmpTableSnapshot, SnapshotError> {
    let next_slot = r.take_u32()?;
    let next_echo_id = r.take_u16()?;
    let auto_echo_reply = r.take_bool()?;
    let headers = decode_dirty_pages(r)?;
    let rows = decode_dirty_pages(r)?;
    let q_len = r.take_u32()? as usize;
    let mut rx_queues = Vec::with_capacity(q_len.min(1024));
    for _ in 0..q_len {
        let slot = r.take_u32()?;
        let m_len = r.take_u32()? as usize;
        let mut q = Vec::with_capacity(m_len.min(256));
        for _ in 0..m_len {
            let src_ip = decode_ip_bytes(r)?;
            let icmp_type = r.take_u8()?;
            let code = r.take_u8()?;
            let echo_id = r.take_u16()?;
            let echo_seq = r.take_u16()?;
            let payload = r.take_bytes()?.to_vec();
            let dst_ip = if src_ip.version == 6 {
                IpAddrBytes::UNSPEC_V6
            } else {
                IpAddrBytes::UNSPEC_V4
            };
            q.push(IcmpRxMessage {
                src_ip,
                dst_ip,
                ifindex: if dst_ip.is_loopback() { 1 } else { 2 },
                icmp_type,
                code,
                echo_id,
                echo_seq,
                tos: 0,
                ttl: 64,
                payload,
            });
        }
        rx_queues.push((slot, q));
    }
    Ok(IcmpTableSnapshot {
        next_slot,
        next_echo_id,
        auto_echo_reply,
        headers,
        rows,
        rx_queues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::JobId;
    use crate::stack::NetStack;

    fn sample_encoded_rvns() -> Vec<u8> {
        let stack = NetStack::new_default(JobId::new(1, 42));
        stack.snapshot_transient().encode()
    }

    #[test]
    fn rvns_encode_decode_round_trip() {
        let encoded = sample_encoded_rvns();
        assert_eq!(&encoded[0..4], &NET_STACK_SNAPSHOT_MAGIC);
        let decoded = NetStackSnapshot::decode(&encoded).expect("valid RVNS decode");
        assert_eq!(decoded.mode, SnapshotMode::Transient);
        assert!(!decoded.transient_secrets_stripped);
        assert_eq!(decoded.encode(), encoded);
    }

    #[test]
    fn rvns_decode_rejects_malformed_inputs() {
        let valid = sample_encoded_rvns();

        // Empty and truncated headers / bodies.
        assert!(matches!(
            NetStackSnapshot::decode(&[]),
            Err(SnapshotError::UnexpectedEof)
        ));
        assert!(matches!(
            NetStackSnapshot::decode(&valid[..3]),
            Err(SnapshotError::UnexpectedEof)
        ));
        assert!(matches!(
            NetStackSnapshot::decode(&valid[..12]),
            Err(SnapshotError::UnexpectedEof)
        ));
        assert!(matches!(
            NetStackSnapshot::decode(&valid[..valid.len() - 1]),
            Err(SnapshotError::UnexpectedEof)
        ));

        // Bad magic.
        let mut bad_magic = valid.clone();
        bad_magic[0..4].copy_from_slice(b"XXXX");
        assert!(matches!(
            NetStackSnapshot::decode(&bad_magic),
            Err(SnapshotError::BadMagic)
        ));

        // Unsupported version.
        let mut bad_ver = valid.clone();
        bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert!(matches!(
            NetStackSnapshot::decode(&bad_ver),
            Err(SnapshotError::UnsupportedVersion(99))
        ));

        // Invalid SnapshotMode tag (byte 6).
        let mut bad_mode = valid.clone();
        bad_mode[6] = 2;
        assert!(matches!(
            NetStackSnapshot::decode(&bad_mode),
            Err(SnapshotError::InvalidData(_))
        ));

        // Invalid bool tag for transient_secrets_stripped (byte 7).
        let mut bad_bool = valid.clone();
        bad_bool[7] = 2;
        assert!(matches!(
            NetStackSnapshot::decode(&bad_bool),
            Err(SnapshotError::InvalidData(_))
        ));

        // Invalid NetSchemaVersion tag (byte 8).
        let mut bad_schema = valid.clone();
        bad_schema[8] = 99;
        assert!(matches!(
            NetStackSnapshot::decode(&bad_schema),
            Err(SnapshotError::InvalidData(_))
        ));

        // Excessive length field (iface payload len at offset 26..30).
        let mut huge_len = valid.clone();
        huge_len[26..30].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            NetStackSnapshot::decode(&huge_len),
            Err(SnapshotError::UnexpectedEof)
        ));

        // Trailing bytes.
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        assert!(matches!(
            NetStackSnapshot::decode(&trailing),
            Err(SnapshotError::InvalidData(_))
        ));
    }
}
