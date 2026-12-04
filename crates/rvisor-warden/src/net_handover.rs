#![forbid(unsafe_code)]

//! M8 `RVHO` Network Handover Integration for `rvisor-warden` (Issue #800).
//!
//! Wires `rvisor-kernel-net`'s [`NetSubsystem`] / [`NetStack`] + [`TlsConnTable`] +
//! `#722` [`TcpConnTable`] (`TableSchemaUpgrade` `V1 -> V2 -> V3`) and
//! `rvisor-worker-switch`'s [`WardenShmNicHandle`] / [`StandbyWardenShmNic`] into
//! `rvisor-warden-snapshot`'s single-commit `RVHO` blue-green handover protocol
//! over [`UnixSocketHandoverTransport`] (`SCM_RIGHTS`).
//!
//! # Safety & Correctness Invariants
//! - **Zero replayed/dropped NIC frames (Hazard S:D11.1):** Blue exports cloned
//!   `SwitchNic` FDs (`WardenShmNicHandle::try_clone_handover_fds`) without
//!   closing or mutating its live rings. Green attaches them via
//!   [`WardenShmNicHandle::attach_standby`] into a read-only [`StandbyWardenShmNic`]
//!   that performs ZERO writes to shared-memory `head`/`tail` indices before
//!   `Commit`. On rollback, dropping [`StandbyWardenShmNic`] leaves Blue's rings
//!   completely untouched. On commit, Blue retires via
//!   [`WardenShmNicHandle::detach_for_handover`] (without setting `STATE_CLOSED`)
//!   and Green activates via [`StandbyWardenShmNic::commit`].
//! - **Zero reused TLS 1.3 record numbers (Hazard S:D11.1):** Green restores
//!   [`TlsConnTable`] in standby mode (`standby = true`), which refuses all
//!   encrypt/decrypt/KeyUpdate operations (`RecordLayerError::StandbyNotCommitted`)
//!   until `Commit` arrives and [`TlsConnTable::commit_standby_all`] runs. On
//!   commit, Blue retires and wipes its [`TlsConnTable`] without thawing.
//! - **Lock discipline (`#800`):** `rvisor_kernel_table::held_lock_count() == 0`
//!   is verified at every Blue and Green handover callback boundary so no kernel,
//!   network, or switch lock is ever held across `UnixSocketHandoverTransport` I/O.

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{Ordering, compiler_fence};

#[cfg(unix)]
use rvisor_kernel_net::stack::{NetStack, NetStackSnapshot};
#[cfg(unix)]
use rvisor_kernel_net::tcp::{
    COL_RTT_NS_V3, COL_SACK_CUBIC_RACK, COL_TCP_HOT, NetSchemaVersion, RttNsV3Row,
    SackCubicRackRow, TcpConfig, TcpConnTable, TcpHotRow, TcpV1ToV2Upgrade, TcpV2ToV3Upgrade,
    tcp_table_schema,
};
#[cfg(unix)]
use rvisor_kernel_net::tls::{SnapshotKind, TlsConnTable, TlsTableSnapshotFull};
#[cfg(unix)]
use rvisor_kernel_net::vfs_seam::NetSubsystem;
#[cfg(unix)]
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnUpgradePlan, PersistError, TableSchemaDescriptor, TableSchemaUpgrade,
    held_lock_count,
};
#[cfg(unix)]
use rvisor_protocol::{JobId, PlacementEpoch};
#[cfg(unix)]
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, BlueHandoverOutcome, CrashInjector, ExtentPayloadDescriptor,
    ExternalFdDescriptor, ExternalFdKind, GreenHandoverCallbacks, GreenHandoverOutcome,
    HandoverEnvelope, HandoverError, HandoverMetadata, LoadedHandoverTable, MigrationRowView,
    MultiHopSchemaStep, PlacementEpochFence, SchemaRegistry, SnapshotTableTarget,
    TableImageDescriptor, TableTarget, load_handover_tables, run_blue_handover, run_green_handover,
    table_schema_digest,
};
#[cfg(unix)]
use rvisor_worker_switch::{StandbyWardenShmNic, WardenShmHandoverFds, WardenShmNicHandle};

#[cfg(unix)]
use crate::handover_transport::{UnixSocketHandoverTransport, create_payload_fd, read_payload_fd};

/// Binary magic header for the network handover inline metadata payload (`"RVNW"`).
#[cfg(unix)]
pub const NET_HANDOVER_INLINE_MAGIC: [u8; 4] = rvisor_protocol::magic::NET_HANDOVER_INLINE_MAGIC;

/// Current wire version for the network handover inline metadata payload.
#[cfg(unix)]
pub const NET_HANDOVER_INLINE_VERSION: u16 = 1;

/// Canonical [`ExtentPayloadDescriptor::label`] for the serialized [`NetStackSnapshot`].
#[cfg(unix)]
pub const EXTENT_LABEL_NET_STACK: &str = "net_stack_snapshot";

/// Canonical [`ExtentPayloadDescriptor::label`] for the serialized [`TlsTableSnapshotFull`].
#[cfg(unix)]
pub const EXTENT_LABEL_TLS_TABLE: &str = "tls_conn_table";

/// Canonical [`TableImageDescriptor::table_name`] for `#722`'s columnar TCP table.
#[cfg(unix)]
pub const TABLE_NAME_TCP_CONN: &str = "tcp_conn";

/// Exact number of `ExternalFdKind::SwitchNic` FDs transferred for a [`WardenShmNicHandle`].
#[cfg(unix)]
pub const SWITCH_NIC_FD_COUNT: usize = 7;

#[cfg(unix)]
const SWITCH_NIC_FD_LABELS: [&str; SWITCH_NIC_FD_COUNT] = [
    "switch_nic_tx_shm",
    "switch_nic_tx_wake_rx",
    "switch_nic_tx_wake_tx",
    "switch_nic_rx_shm",
    "switch_nic_rx_wake_rx",
    "switch_nic_rx_wake_tx",
    "switch_nic_fd_sock",
];

#[cfg(unix)]
fn wipe_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    core::hint::black_box(buf);
    compiler_fence(Ordering::SeqCst);
}

/// RAII byte buffer that zeroizes its contents on [`Drop`], guaranteeing raw
/// serialized TLS secrets are wiped on every normal and early-error path.
#[cfg(unix)]
struct ZeroizeVec(Vec<u8>);

#[cfg(unix)]
impl ZeroizeVec {
    fn as_slice(&self) -> &[u8] {
        &self.0
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

#[cfg(unix)]
impl Drop for ZeroizeVec {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

#[cfg(unix)]
fn check_no_held_locks(context: &str, counter: &mut usize) -> Result<(), HandoverError> {
    let held = held_lock_count();
    if held != 0 {
        return Err(HandoverError::Callback(format!(
            "lock discipline violation at {context}: held_lock_count() == {held} (expected 0)"
        )));
    }
    *counter += 1;
    Ok(())
}

// ============================================================================
// Inline Network Metadata Codec
// ============================================================================

#[cfg(unix)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct NetHandoverInlineMeta {
    has_nic: bool,
    tx_capacity: u32,
    tx_max_msg_len: u32,
    rx_capacity: u32,
    rx_max_msg_len: u32,
    rx_consumer_idx: u64,
}

#[cfg(unix)]
impl NetHandoverInlineMeta {
    const WIRE_LEN: usize = 4 + 2 + 1 + 1 + 4 * 4 + 8;

    fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::WIRE_LEN);
        out.extend_from_slice(&NET_HANDOVER_INLINE_MAGIC);
        out.extend_from_slice(&NET_HANDOVER_INLINE_VERSION.to_le_bytes());
        out.push(u8::from(self.has_nic));
        out.push(0); // reserved
        out.extend_from_slice(&self.tx_capacity.to_le_bytes());
        out.extend_from_slice(&self.tx_max_msg_len.to_le_bytes());
        out.extend_from_slice(&self.rx_capacity.to_le_bytes());
        out.extend_from_slice(&self.rx_max_msg_len.to_le_bytes());
        out.extend_from_slice(&self.rx_consumer_idx.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, HandoverError> {
        if bytes.len() != Self::WIRE_LEN {
            return Err(HandoverError::InvalidEnvelope(format!(
                "invalid net handover inline metadata length: expected {}, got {}",
                Self::WIRE_LEN,
                bytes.len()
            )));
        }
        if bytes[0..4] != NET_HANDOVER_INLINE_MAGIC {
            return Err(HandoverError::InvalidEnvelope(
                "invalid net handover inline metadata magic".into(),
            ));
        }
        let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
        if ver != NET_HANDOVER_INLINE_VERSION {
            return Err(HandoverError::Protocol(format!(
                "unsupported net handover inline metadata version {ver}"
            )));
        }
        let has_nic = match bytes[6] {
            0 => false,
            1 => true,
            other => {
                return Err(HandoverError::Protocol(format!(
                    "invalid has_nic flag {other}"
                )));
            }
        };
        if bytes[7] != 0 {
            return Err(HandoverError::Protocol(
                "non-zero reserved byte in net handover inline metadata".into(),
            ));
        }
        Ok(Self {
            has_nic,
            tx_capacity: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            tx_max_msg_len: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            rx_capacity: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            rx_max_msg_len: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            rx_consumer_idx: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        })
    }
}

// ============================================================================
// #722 Multi-Hop `TcpConnTable` Schema Upgrade Registration (`V1 -> V2 -> V3`)
// ============================================================================

#[cfg(unix)]
struct TcpV1ToV2MultiHopStep;

#[cfg(unix)]
impl MultiHopSchemaStep for TcpV1ToV2MultiHopStep {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        TcpV1ToV2Upgrade.plan(source, target)
    }
}

#[cfg(unix)]
struct TcpV2ToV3MultiHopStep;

#[cfg(unix)]
impl MultiHopSchemaStep for TcpV2ToV3MultiHopStep {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        TcpV2ToV3Upgrade.plan(source, target)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name != COL_RTT_NS_V3 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source_row.source_schema().schema_version,
                to_version: 3,
                reason: format!(
                    "unexpected transform_row target column `{}`",
                    target_col.name
                ),
            });
        }
        if dst.len() != RttNsV3Row::SIZE {
            return Err(PersistError::CorruptImage(
                "rtt_ns_v3 destination slice length mismatch",
            ));
        }
        let hot_bytes = source_row
            .column_bytes_by_name(COL_TCP_HOT)
            .filter(|b| b.len() == TcpHotRow::SIZE)
            .ok_or(PersistError::CorruptImage(
                "missing or truncated tcp_hot column during rtt_ns_v3 multi-hop transform",
            ))?;
        let warm_bytes = source_row
            .column_bytes_by_name(COL_SACK_CUBIC_RACK)
            .filter(|b| b.len() == SackCubicRackRow::SIZE)
            .ok_or(PersistError::CorruptImage(
                "missing or truncated sack_cubic_rack column during rtt_ns_v3 multi-hop transform",
            ))?;
        let hot = TcpHotRow::decode(hot_bytes);
        let warm = SackCubicRackRow::decode(warm_bytes);
        RttNsV3Row {
            srtt_ns: u64::from(hot.srtt_us) * 1_000,
            rttvar_ns: u64::from(hot.rttvar_us) * 1_000,
            min_rtt_ns: u64::from(warm.rack_min_rtt_us) * 1_000,
            rto_ns: u64::from(hot.rto_us) * 1_000,
        }
        .encode(dst);
        Ok(())
    }
}

/// Register `#722`'s `tcp_conn` multi-hop schema upgrade chain (`V1 -> V2 -> V3`)
/// into `registry` so [`load_handover_tables`] can upgrade `V1 -> V2`, `V2 -> V3`,
/// or chained `V1 -> V2 -> V3` in a single zero-copy pass.
#[cfg(unix)]
pub fn register_tcp_schema_upgrades(registry: &mut SchemaRegistry, chunk_shift: u32) {
    registry.register_multi_hop_step(
        TABLE_NAME_TCP_CONN,
        NetSchemaVersion::V1 as u32,
        NetSchemaVersion::V2 as u32,
        Some(tcp_table_schema(NetSchemaVersion::V2, chunk_shift)),
        Box::new(TcpV1ToV2MultiHopStep),
    );
    registry.register_multi_hop_step(
        TABLE_NAME_TCP_CONN,
        NetSchemaVersion::V2 as u32,
        NetSchemaVersion::V3 as u32,
        None,
        Box::new(TcpV2ToV3MultiHopStep),
    );
}

/// Persist a quiesced [`TcpConnTable`] into a `(TableImageDescriptor, image_bytes)` pair
/// ready for inclusion in [`BlueNetHandoverConfig::tcp_table_image`].
#[cfg(unix)]
pub fn export_tcp_table_descriptor(
    table: &TcpConnTable,
) -> Result<(TableImageDescriptor, Vec<u8>), HandoverError> {
    let bytes = table
        .table
        .dump_full()
        .map_err(|e| HandoverError::Callback(format!("dump tcp_conn table failed: {e}")))?;
    let schema = table.table.schema_descriptor();
    let desc = TableImageDescriptor {
        table_name: TABLE_NAME_TCP_CONN.to_owned(),
        schema_epoch: schema.schema_version,
        schema_digest: table_schema_digest(&schema),
        byte_len: bytes.len() as u64,
        fd_index: 0,
    };
    Ok((desc, bytes))
}

// ============================================================================
// Blue Side: Quiesce -> Export FDs & Snapshots -> Commit or Rollback
// ============================================================================

/// Configuration for the Blue side of an M8 network blue-green handover.
#[cfg(unix)]
pub struct BlueNetHandoverConfig {
    pub build_id: u32,
    pub min_compatible_build: u32,
    pub schema_epoch: u32,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub handover_id: u64,
    /// Optional `#722` `tcp_conn` table image to transfer for `V1 -> V2 -> V3` upgrade on Green.
    pub tcp_table_image: Option<(TableImageDescriptor, Vec<u8>)>,
}

/// Live Blue-side network state participating in an M8 `RVHO` blue-green handover.
#[cfg(unix)]
pub struct BlueNetHandoverState {
    pub net: Arc<NetSubsystem>,
    pub tls: TlsConnTable,
    pub nic: Option<WardenShmNicHandle>,
    /// `true` while Blue's network dataplane is quiesced during the handover window.
    pub quiesced: bool,
    /// `true` once Blue has retired after `Commit` (NIC detached, TLS secrets wiped).
    pub retired: bool,
}

#[cfg(unix)]
impl BlueNetHandoverState {
    /// Wrap Blue's live [`NetSubsystem`], [`TlsConnTable`], and optional [`WardenShmNicHandle`].
    pub fn new(net: Arc<NetSubsystem>, tls: TlsConnTable, nic: Option<WardenShmNicHandle>) -> Self {
        Self {
            net,
            tls,
            nic,
            quiesced: false,
            retired: false,
        }
    }
}

/// Result returned by [`handover_net_blue`].
#[cfg(unix)]
#[derive(Debug)]
pub struct BlueNetHandoverResult {
    pub outcome: BlueHandoverOutcome,
    /// Number of `held_lock_count() == 0` assertions verified across Blue callbacks.
    pub lock_checks_passed: usize,
}

/// Execute the Blue side of an M8 `RVHO` network blue-green handover over
/// [`UnixSocketHandoverTransport`].
#[cfg(unix)]
pub fn handover_net_blue(
    state: &mut BlueNetHandoverState,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    config: BlueNetHandoverConfig,
) -> BlueNetHandoverResult {
    struct BlueNetCallbacks<'a> {
        state: &'a mut BlueNetHandoverState,
        config: BlueNetHandoverConfig,
        prepared: bool,
        wakers_saved: bool,
        saved_tx_waker: Option<Arc<dyn Fn() + Send + Sync>>,
        saved_timer_waker: Option<Arc<dyn Fn() + Send + Sync>>,
        lock_checks_passed: usize,
    }

    impl BlueHandoverCallbacks<OwnedFd> for BlueNetCallbacks<'_> {
        fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
            check_no_held_locks("blue::prepare::entry", &mut self.lock_checks_passed)?;

            // 1. Quiesce Blue's network dataplane so no NIC rings or TLS records mutate
            //    during the handover window, saving Blue's wakers for rollback restoration.
            self.state.quiesced = true;
            self.saved_tx_waker = self.state.net.swap_tx_waker(None);
            self.saved_timer_waker = self.state.net.swap_timer_waker(None);
            self.wakers_saved = true;

            let mut fds: Vec<OwnedFd> = Vec::new();
            let mut extents: Vec<ExtentPayloadDescriptor> = Vec::new();
            let mut tables: Vec<TableImageDescriptor> = Vec::new();
            let mut external_fds: Vec<ExternalFdDescriptor> = Vec::new();

            // 2. Export switch NIC FDs via `try_clone_handover_fds()` WITHOUT modifying or
            //    closing Blue's own `WardenShmNicHandle` (preserving clean rollback).
            let inline_meta = if let Some(ref nic) = self.state.nic {
                let rx_cursor = nic.rx_consumer_idx();
                self.state.net.stack().set_rx_consumer_idx(rx_cursor);

                let cloned = nic.try_clone_handover_fds().map_err(|e| {
                    HandoverError::Callback(format!("export SwitchNic handover FDs failed: {e}"))
                })?;
                let nic_fds: [OwnedFd; SWITCH_NIC_FD_COUNT] = [
                    cloned.tx_shm_fd,
                    cloned.tx_wake_rx_fd,
                    cloned.tx_wake_tx_fd,
                    cloned.rx_shm_fd,
                    cloned.rx_wake_rx_fd,
                    cloned.rx_wake_tx_fd,
                    cloned.fd_sock,
                ];
                for (logical_id, (label, fd)) in
                    SWITCH_NIC_FD_LABELS.iter().zip(nic_fds).enumerate()
                {
                    let fd_index = fds.len() as u32;
                    fds.push(fd);
                    external_fds.push(ExternalFdDescriptor {
                        kind: ExternalFdKind::SwitchNic,
                        logical_id: logical_id as u32,
                        label: (*label).to_owned(),
                        fd_index,
                    });
                }

                NetHandoverInlineMeta {
                    has_nic: true,
                    tx_capacity: nic.tx_capacity(),
                    tx_max_msg_len: nic.tx_max_msg_len(),
                    rx_capacity: nic.rx_capacity(),
                    rx_max_msg_len: nic.rx_max_msg_len(),
                    rx_consumer_idx: rx_cursor,
                }
            } else {
                NetHandoverInlineMeta {
                    has_nic: false,
                    tx_capacity: 0,
                    tx_max_msg_len: 0,
                    rx_capacity: 0,
                    rx_max_msg_len: 0,
                    rx_consumer_idx: self.state.net.stack().rx_consumer_idx(),
                }
            };

            // 3. Serialize `NetStack` transient snapshot into an anonymous payload FD.
            let net_snap = self.state.net.stack().snapshot_transient();
            let net_bytes = net_snap.encode();
            let net_fd = create_payload_fd(&net_bytes)?;
            let net_fd_idx = fds.len() as u32;
            fds.push(net_fd);
            extents.push(ExtentPayloadDescriptor {
                object_id: 0,
                label: EXTENT_LABEL_NET_STACK.to_owned(),
                byte_len: net_bytes.len() as u64,
                fd_index: net_fd_idx,
                sha256: None,
            });

            // 4. Serialize `TlsConnTable` transient snapshot into an anonymous payload FD,
            //    wrapping encoded bytes in `ZeroizeVec` so they are wiped on every path.
            let tls_snap = self.state.tls.snapshot_full(SnapshotKind::Transient);
            let tls_bytes = ZeroizeVec(tls_snap.encode());
            let tls_len = tls_bytes.len() as u64;
            let tls_fd = create_payload_fd(tls_bytes.as_slice())?;
            drop(tls_bytes);
            drop(tls_snap);
            let tls_fd_idx = fds.len() as u32;
            fds.push(tls_fd);
            extents.push(ExtentPayloadDescriptor {
                object_id: 1,
                label: EXTENT_LABEL_TLS_TABLE.to_owned(),
                byte_len: tls_len,
                fd_index: tls_fd_idx,
                sha256: None,
            });

            // 5. Attach optional `#722` `tcp_conn` table image FD for `V1 -> V2 -> V3` upgrade.
            if let Some((mut desc, table_bytes)) = self.config.tcp_table_image.take() {
                let tbl_fd = create_payload_fd(&table_bytes)?;
                desc.byte_len = table_bytes.len() as u64;
                desc.fd_index = fds.len() as u32;
                fds.push(tbl_fd);
                tables.push(desc);
            }

            let envelope = HandoverEnvelope {
                metadata: HandoverMetadata {
                    build_id: self.config.build_id,
                    min_compatible_build: self.config.min_compatible_build,
                    schema_epoch: self.config.schema_epoch,
                    job_id: self.config.job_id,
                    placement_epoch: self.config.placement_epoch,
                    handover_id: self.config.handover_id,
                },
                tables,
                extents,
                external_fds,
                manifest_id: None,
                inline_payload: inline_meta.encode(),
                expected_fd_count: fds.len() as u32,
            };

            check_no_held_locks("blue::prepare::exit", &mut self.lock_checks_passed)?;
            self.prepared = true;
            Ok((envelope, fds))
        }

        fn thaw_on_rollback(&mut self) {
            if self.prepared {
                assert_eq!(
                    held_lock_count(),
                    0,
                    "lock discipline violation at blue::thaw_on_rollback"
                );
                self.lock_checks_passed += 1;
            }
            // Blue's `WardenShmNicHandle`, `NetSubsystem`, and `TlsConnTable` were never
            // detached or mutated; restore Blue's saved wakers and unquiesce so a live
            // `WardenShmNicPump` and timer thread resume without stalling.
            if self.wakers_saved {
                self.wakers_saved = false;
                let tx_waker = self.saved_tx_waker.take();
                let timer_waker = self.saved_timer_waker.take();
                self.state.net.set_tx_waker(tx_waker.clone());
                self.state.net.set_timer_waker(timer_waker.clone());
                if let Some(w) = tx_waker
                    && self.state.net.stack().has_pending_tx()
                {
                    w();
                }
                if let Some(w) = timer_waker
                    && self.state.net.next_timer_deadline_us().is_some()
                {
                    self.state.net.unpark_timers();
                    w();
                }
            }
            self.state.quiesced = false;
        }

        fn exit_after_commit(&mut self) {
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at blue::exit_after_commit"
            );
            self.lock_checks_passed += 1;
            // Drop saved wakers without reinstalling them now that Blue is retiring.
            self.wakers_saved = false;
            self.saved_tx_waker = None;
            self.saved_timer_waker = None;
            // Retire Blue's NIC handle WITHOUT setting `STATE_CLOSED` on the shared rings so
            // Green's committed `StandbyWardenShmNic` takes over seamlessly.
            if let Some(nic) = self.state.nic.take() {
                nic.detach_for_handover();
            }
            // Wipe Blue's TLS connection table so Blue can NEVER reuse a TLS 1.3 record number.
            self.state.tls = TlsConnTable::new();
            self.state.retired = true;
        }
    }

    let mut cb = BlueNetCallbacks {
        state,
        config,
        prepared: false,
        wakers_saved: false,
        saved_tx_waker: None,
        saved_timer_waker: None,
        lock_checks_passed: 0,
    };
    let outcome = run_blue_handover(transport, lease_fence, injector, &mut cb);
    BlueNetHandoverResult {
        outcome,
        lock_checks_passed: cb.lock_checks_passed,
    }
}

// ============================================================================
// Green Side: Load & Upgrade -> Standby -> Commit or Abort
// ============================================================================

/// Staged Green-side network state held strictly in standby until `Commit` arrives.
#[cfg(unix)]
pub struct StagedGreenNetState {
    pub net: Arc<NetSubsystem>,
    /// Restored in standby mode (`standby == true`): refuses encrypt/decrypt until `Commit`.
    pub tls: TlsConnTable,
    /// Read-only standby NIC handle: performs ZERO writes to ring `head`/`tail` until `Commit`.
    pub standby_nic: Option<StandbyWardenShmNic>,
    /// Optional `#722` `TcpConnTable` upgraded via [`load_handover_tables`].
    pub tcp_table: Option<TcpConnTable>,
    /// Summary of upgraded tables loaded during `load_and_upgrade`.
    pub loaded_tables: Vec<LoadedHandoverTable>,
}

/// Optional callback invoked on Green right after staging (strictly before `Ready`/`Commit`).
#[cfg(unix)]
pub type OnStagedHook =
    Box<dyn FnMut(&mut StagedGreenNetState) -> Result<(), HandoverError> + Send>;

/// Configuration for the Green side of an M8 network blue-green handover.
#[cfg(unix)]
pub struct GreenNetHandoverConfig {
    pub green_build_id: u32,
    pub tcp_config: TcpConfig,
    pub nic_spin_iters: u32,
    /// When `true`, upgrades older `NetStackSnapshot` versions (`V1 -> V2 -> V3`) on restore.
    pub upgrade_net_stack_to_latest: bool,
    /// Optional target [`TcpConnTable`] (e.g. V3) for `#722` `TableSchemaUpgrade` loading.
    pub target_tcp_table: Option<TcpConnTable>,
    /// Schema registry used by [`load_handover_tables`].
    pub schema_registry: SchemaRegistry,
    /// Optional inspection/guard-probing callback run strictly while Green is in standby.
    pub on_staged: Option<OnStagedHook>,
}

/// Active committed Green-side network state produced ONLY after receiving `Commit`.
#[cfg(unix)]
pub struct CommittedGreenNetState {
    pub net: Arc<NetSubsystem>,
    pub tls: TlsConnTable,
    pub nic: Option<WardenShmNicHandle>,
    pub tcp_table: Option<TcpConnTable>,
    pub loaded_tables: Vec<LoadedHandoverTable>,
}

/// Result returned by [`handover_net_green`].
#[cfg(unix)]
pub struct GreenNetHandoverResult {
    pub outcome: GreenHandoverOutcome,
    /// Committed active network state (present iff `Commit` succeeded).
    pub committed: Option<CommittedGreenNetState>,
    /// `true` if `abort_staged` ran on pre-commit failure/rejection/crash.
    pub aborted: bool,
    /// Number of `held_lock_count() == 0` assertions verified across Green callbacks.
    pub lock_checks_passed: usize,
}

/// Execute the Green side of an M8 `RVHO` network blue-green handover over
/// [`UnixSocketHandoverTransport`].
#[cfg(unix)]
pub fn handover_net_green(
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    config: GreenNetHandoverConfig,
) -> GreenNetHandoverResult {
    struct GreenNetCallbacks {
        config: GreenNetHandoverConfig,
        staged: Option<StagedGreenNetState>,
        committed: Option<CommittedGreenNetState>,
        aborted: bool,
        lock_checks_passed: usize,
    }

    impl GreenHandoverCallbacks<OwnedFd> for GreenNetCallbacks {
        fn load_and_upgrade(
            &mut self,
            envelope: &HandoverEnvelope,
            fds: Vec<OwnedFd>,
        ) -> Result<(), HandoverError> {
            check_no_held_locks(
                "green::load_and_upgrade::entry",
                &mut self.lock_checks_passed,
            )?;

            let inline_meta = NetHandoverInlineMeta::decode(&envelope.inline_payload)?;
            let mut fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();

            // 1. Open transferred `ExternalFdKind::SwitchNic` FDs as `StandbyWardenShmNic`
            //    (MUST NOT poll, consume, or modify RX/TX ring indices before `Commit`).
            let standby_nic = if inline_meta.has_nic {
                let mut nic_slots: [Option<OwnedFd>; SWITCH_NIC_FD_COUNT] = Default::default();
                for ext in &envelope.external_fds {
                    if ext.kind != ExternalFdKind::SwitchNic {
                        continue;
                    }
                    let slot_idx = ext.logical_id as usize;
                    if slot_idx >= SWITCH_NIC_FD_COUNT {
                        return Err(HandoverError::InvalidEnvelope(format!(
                            "SwitchNic logical_id {} out of range (expected 0..{SWITCH_NIC_FD_COUNT})",
                            ext.logical_id
                        )));
                    }
                    if nic_slots[slot_idx].is_some() {
                        return Err(HandoverError::InvalidEnvelope(format!(
                            "duplicate SwitchNic logical_id {}",
                            ext.logical_id
                        )));
                    }
                    let fd = fd_slots
                        .get_mut(ext.fd_index as usize)
                        .and_then(Option::take)
                        .ok_or_else(|| {
                            HandoverError::InvalidEnvelope(format!(
                                "missing SwitchNic fd_index {}",
                                ext.fd_index
                            ))
                        })?;
                    nic_slots[slot_idx] = Some(fd);
                }

                let mut iter = nic_slots.into_iter();
                let mut take_nic_fd = |idx: usize| -> Result<OwnedFd, HandoverError> {
                    iter.next().flatten().ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing required SwitchNic FD logical_id {idx}"
                        ))
                    })
                };
                let handover_fds = WardenShmHandoverFds {
                    tx_shm_fd: take_nic_fd(0)?,
                    tx_wake_rx_fd: take_nic_fd(1)?,
                    tx_wake_tx_fd: take_nic_fd(2)?,
                    rx_shm_fd: take_nic_fd(3)?,
                    rx_wake_rx_fd: take_nic_fd(4)?,
                    rx_wake_tx_fd: take_nic_fd(5)?,
                    fd_sock: take_nic_fd(6)?,
                };
                let standby =
                    WardenShmNicHandle::attach_standby(handover_fds, self.config.nic_spin_iters)
                        .map_err(|e| {
                            HandoverError::Callback(format!(
                                "attach StandbyWardenShmNic failed: {e}"
                            ))
                        })?;
                if standby.tx_capacity() != inline_meta.tx_capacity
                    || standby.tx_max_msg_len() != inline_meta.tx_max_msg_len
                    || standby.rx_capacity() != inline_meta.rx_capacity
                    || standby.rx_max_msg_len() != inline_meta.rx_max_msg_len
                {
                    return Err(HandoverError::InvalidEnvelope(
                        "StandbyWardenShmNic ring geometry does not match handover envelope".into(),
                    ));
                }
                Some(standby)
            } else {
                None
            };

            // 2. Read & decode `NetStackSnapshot` and `TlsTableSnapshotFull` payload FDs.
            //    Wrap raw TLS bytes in `ZeroizeVec` so any early `?` error wipes them on drop.
            let mut net_bytes_opt: Option<Vec<u8>> = None;
            let mut tls_bytes_opt: Option<ZeroizeVec> = None;
            for desc in &envelope.extents {
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing extent fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                let expected_len = usize::try_from(desc.byte_len).map_err(|_| {
                    HandoverError::Protocol(format!(
                        "extent `{}` byte_len exceeds usize: {}",
                        desc.label, desc.byte_len
                    ))
                })?;
                let bytes = read_payload_fd(&fd, &desc.label, expected_len)?;
                match desc.label.as_str() {
                    EXTENT_LABEL_NET_STACK => net_bytes_opt = Some(bytes),
                    EXTENT_LABEL_TLS_TABLE => tls_bytes_opt = Some(ZeroizeVec(bytes)),
                    _ => {}
                }
            }

            let net_bytes = net_bytes_opt.ok_or_else(|| {
                HandoverError::InvalidEnvelope(format!(
                    "missing required `{EXTENT_LABEL_NET_STACK}` extent payload"
                ))
            })?;
            let mut net_snap = NetStackSnapshot::decode(&net_bytes).map_err(|e| {
                HandoverError::Protocol(format!("decode NetStackSnapshot failed: {e}"))
            })?;
            if self.config.upgrade_net_stack_to_latest {
                net_snap.upgrade_to_latest().map_err(|e| {
                    HandoverError::Callback(format!("NetStackSnapshot upgrade failed: {e}"))
                })?;
            }
            let restored_stack = NetStack::restore_snapshot(&net_snap, self.config.tcp_config)
                .map_err(|e| {
                    HandoverError::Callback(format!("restore NetStack snapshot failed: {e}"))
                })?;
            restored_stack.set_rx_consumer_idx(inline_meta.rx_consumer_idx);
            let net = NetSubsystem::new(Arc::new(restored_stack));

            let tls_bytes = tls_bytes_opt.ok_or_else(|| {
                HandoverError::InvalidEnvelope(format!(
                    "missing required `{EXTENT_LABEL_TLS_TABLE}` extent payload"
                ))
            })?;
            let tls_decode_res = TlsTableSnapshotFull::decode(tls_bytes.as_slice());
            drop(tls_bytes);
            let tls_snap = tls_decode_res.map_err(|e| {
                HandoverError::Protocol(format!("decode TlsTableSnapshotFull failed: {e}"))
            })?;
            // Restore TLS connections strictly in standby mode (`standby = true`):
            // any encrypt/decrypt before `Commit` MUST fail with `StandbyNotCommitted`.
            let tls = TlsConnTable::restore_full_lazy(&tls_snap, true).map_err(|e| {
                HandoverError::Callback(format!("restore standby TlsConnTable failed: {e}"))
            })?;
            drop(tls_snap);

            // 3. Run `#722`'s `TableSchemaUpgrade` (`V1 -> V2 -> V3`) on any transferred
            //    table images via `load_handover_tables`, preserving Blue's source image.
            let mut tcp_table = self.config.target_tcp_table.take();
            let loaded_tables = if !envelope.tables.is_empty() {
                let tbl = tcp_table.as_mut().ok_or_else(|| {
                    HandoverError::Callback(
                        "envelope carries table images, but Green has no target TcpConnTable"
                            .into(),
                    )
                })?;
                let mut target = TableTarget::new(TABLE_NAME_TCP_CONN, &mut tbl.table);
                let mut targets: [&mut dyn SnapshotTableTarget; 1] = [&mut target];
                load_handover_tables(
                    envelope,
                    &self.config.schema_registry,
                    &mut targets,
                    |fd_index| {
                        let fd = fd_slots
                            .get(fd_index as usize)
                            .and_then(Option::as_ref)
                            .ok_or_else(|| {
                                HandoverError::InvalidEnvelope(format!(
                                    "missing table fd_index {fd_index}"
                                ))
                            })?;
                        let desc = envelope
                            .tables
                            .iter()
                            .find(|t| t.fd_index == fd_index)
                            .ok_or_else(|| {
                                HandoverError::InvalidEnvelope(format!(
                                    "unknown table fd_index {fd_index}"
                                ))
                            })?;
                        let expected_len = usize::try_from(desc.byte_len).map_err(|_| {
                            HandoverError::Protocol(format!(
                                "table `{}` byte_len exceeds usize: {}",
                                desc.table_name, desc.byte_len
                            ))
                        })?;
                        read_payload_fd(fd, &desc.table_name, expected_len)
                    },
                )?
            } else {
                Vec::new()
            };

            let mut staged = StagedGreenNetState {
                net,
                tls,
                standby_nic,
                tcp_table,
                loaded_tables,
            };

            if let Some(ref mut hook) = self.config.on_staged {
                hook(&mut staged)?;
            }

            self.staged = Some(staged);
            check_no_held_locks(
                "green::load_and_upgrade::exit",
                &mut self.lock_checks_passed,
            )?;
            Ok(())
        }

        fn resume_guest(&mut self) -> Result<(), HandoverError> {
            check_no_held_locks("green::resume_guest::entry", &mut self.lock_checks_passed)?;

            let mut staged = self.staged.take().ok_or_else(|| {
                HandoverError::Callback("resume_guest called without staged network state".into())
            })?;

            // 1. Commit `StandbyWardenShmNic` -> active `WardenShmNicHandle`.
            let nic = match staged.standby_nic.take() {
                Some(standby) => Some(standby.commit().map_err(|e| {
                    HandoverError::Callback(format!("commit StandbyWardenShmNic failed: {e}"))
                })?),
                None => None,
            };

            // 2. Commit standby `TlsConnTable` so record encrypt/decrypt is now enabled.
            staged.tls.commit_standby_all();

            self.committed = Some(CommittedGreenNetState {
                net: staged.net,
                tls: staged.tls,
                nic,
                tcp_table: staged.tcp_table,
                loaded_tables: staged.loaded_tables,
            });

            check_no_held_locks("green::resume_guest::exit", &mut self.lock_checks_passed)?;
            Ok(())
        }

        fn abort_staged(&mut self) {
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at green::abort_staged"
            );
            self.lock_checks_passed += 1;
            // Dropping `StandbyWardenShmNic` performs ZERO writes to shared memory and does
            // NOT set `STATE_CLOSED`. Dropping standby `TlsConnTable` wipes secrets without
            // ever advancing TLS record numbers.
            self.staged = None;
            self.aborted = true;
        }
    }

    let green_build_id = config.green_build_id;
    let mut cb = GreenNetCallbacks {
        config,
        staged: None,
        committed: None,
        aborted: false,
        lock_checks_passed: 0,
    };

    let outcome = run_green_handover(transport, green_build_id, lease_fence, injector, &mut cb);
    GreenNetHandoverResult {
        outcome,
        committed: cb.committed,
        aborted: cb.aborted,
        lock_checks_passed: cb.lock_checks_passed,
    }
}
