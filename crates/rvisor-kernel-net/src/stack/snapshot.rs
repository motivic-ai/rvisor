//! T8 Network Stack Snapshots (Transient vs Durable), deterministic binary codec,
//! and offline M8 schema upgrades.

use crate::abi::{SandboxEpoch, SnapshotError};
use crate::icmp::IcmpTableSnapshot;
use crate::iface::InterfaceTableSnapshot;
use crate::nat::{DomainPolicy, NatTableSnapshot};
use crate::procfs::SysctlConfig;
use crate::tcp::{NetSchemaVersion, TcpEngineSnapshot};
use crate::udp::UdpTableSnapshot;
use crate::wire::nic::CapturedFrame;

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
}
