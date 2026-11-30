//! `rvisor-kernel-table` schema descriptors, [`TableSchemaUpgrade`] hooks, and
//! safe [`TcpConnTable`] persistence adapter for `rvisor-kernel-net`'s columnar
//! TCP tables (`V1 -> V2 -> V3`, direct `V1 -> V3`, and pre-activation canary
//! rollback `V3 -> V2`).
//!
//! All unchanged columns map via [`ColumnUpgradePlan::DirectFromSource`],
//! preserving zero-copy `Host::map_readonly_private` restore semantics in
//! `rvisor-warden-snapshot`.

use std::sync::Arc;

use rvisor_kernel_core::{HostError, LockLevel, ObjectKind};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, ColumnDescriptor, ColumnKind, ColumnUpgradePlan, FrozenColumn,
    GuardedColumn, Handle, LockColumn, PersistError, QuiescenceDomain, RegisteredThread,
    SourceRowView, Table, TableConfig, TableSchemaDescriptor, TableSchemaUpgrade,
};

use crate::buf::ColumnStore;
use crate::tcp::columns::{
    BufMetaRow, ConnTupleRow, EcnTelemetryV2Row, NetSchemaVersion, RttNsV3Row, SackCubicRackRow,
    StatsRow, TABLE_BYTES_PER_CONN_V1, TcpHotRow, TcpOptsRow, TimersRow,
};
use crate::tcp::shard::ShardSnapshot;

// ============================================================================
// ObjectKind Marker & Constants
// ============================================================================

/// [`ObjectKind`] marker for `rvisor-kernel-net` columnar TCP connection tables.
///
/// Uses `KIND_ID = 0xFF10` (non-colliding with `rvisor-kernel-core`,
/// `rvisor-kernel-table`, and `rvisor-kernel-task` object kinds).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct TcpConnKind;

impl ObjectKind for TcpConnKind {
    const KIND_ID: u16 = 0xFF10;
    const NAME: &'static str = "tcp_conn";
    const IS_COUNTED: bool = false;
}

/// Default `log2(slots_per_chunk)` (`256` slots/chunk) for [`TcpConnKind`] tables.
pub const DEFAULT_TCP_TABLE_CHUNK_SHIFT: u32 = 8;

/// Canonical persisted column names for `TcpConnKind` tables.
pub const COL_CONN_TUPLE: &str = "conn_tuple";
pub const COL_TCP_HOT: &str = "tcp_hot";
pub const COL_SACK_CUBIC_RACK: &str = "sack_cubic_rack";
pub const COL_BUF_META: &str = "buf_meta";
pub const COL_TIMERS: &str = "timers";
pub const COL_TCP_OPTS: &str = "tcp_opts";
pub const COL_STATS: &str = "stats";
pub const COL_ECN_TELEMETRY_V2: &str = "ecn_telemetry_v2";
pub const COL_RTT_NS_V3: &str = "rtt_ns_v3";

/// Total persisted plain-data table bytes per connection row at Schema V2
/// (`TABLE_BYTES_PER_CONN_V1 + EcnTelemetryV2Row::SIZE = 436 B`).
pub const TABLE_BYTES_PER_CONN_V2: usize = TABLE_BYTES_PER_CONN_V1 + EcnTelemetryV2Row::SIZE;

/// Total persisted plain-data table bytes per connection row at Schema V3
/// (`TABLE_BYTES_PER_CONN_V2 + RttNsV3Row::SIZE = 468 B`).
pub const TABLE_BYTES_PER_CONN_V3: usize = TABLE_BYTES_PER_CONN_V2 + RttNsV3Row::SIZE;

const _: () = {
    assert!(
        4 + ConnTupleRow::SIZE
            + TcpHotRow::SIZE
            + SackCubicRackRow::SIZE
            + BufMetaRow::SIZE
            + TimersRow::SIZE
            + TcpOptsRow::SIZE
            + StatsRow::SIZE
            == TABLE_BYTES_PER_CONN_V1
    );
    assert!(TABLE_BYTES_PER_CONN_V1 == 420);
    assert!(TABLE_BYTES_PER_CONN_V2 == 436);
    assert!(TABLE_BYTES_PER_CONN_V3 == 468);
};

/// Expected V1 persisted columns in deterministic registration order:
/// `(column_id, name, kind, size)`.
const V1_COLUMN_SPECS: [(u32, &str, ColumnKind, usize); 7] = [
    (1, COL_CONN_TUPLE, ColumnKind::Frozen, ConnTupleRow::SIZE),
    (2, COL_TCP_HOT, ColumnKind::Guarded, TcpHotRow::SIZE),
    (
        3,
        COL_SACK_CUBIC_RACK,
        ColumnKind::Guarded,
        SackCubicRackRow::SIZE,
    ),
    (4, COL_BUF_META, ColumnKind::Guarded, BufMetaRow::SIZE),
    (5, COL_TIMERS, ColumnKind::Guarded, TimersRow::SIZE),
    (6, COL_TCP_OPTS, ColumnKind::Guarded, TcpOptsRow::SIZE),
    (7, COL_STATS, ColumnKind::Guarded, StatsRow::SIZE),
];

const V2_COLUMN_SPEC: (u32, &str, ColumnKind, usize) = (
    8,
    COL_ECN_TELEMETRY_V2,
    ColumnKind::Guarded,
    EcnTelemetryV2Row::SIZE,
);

const V3_COLUMN_SPEC: (u32, &str, ColumnKind, usize) =
    (9, COL_RTT_NS_V3, ColumnKind::Guarded, RttNsV3Row::SIZE);

// ============================================================================
// TableSchemaDescriptor Builders
// ============================================================================

fn build_column_descriptor(
    column_id: u32,
    name: &str,
    kind: ColumnKind,
    size: usize,
    schema_version: u32,
) -> ColumnDescriptor {
    ColumnDescriptor {
        column_id,
        name: name.to_owned(),
        kind,
        elem_size: size as u32,
        elem_stride: size as u32,
        schema_version,
        persisted: true,
        direct_map_compatible: cfg!(target_endian = "little"),
    }
}

/// Construct the canonical [`TableSchemaDescriptor`] for `rvisor-kernel-net`'s
/// columnar TCP connection table at `version` and `chunk_shift`.
pub fn tcp_table_schema(version: NetSchemaVersion, chunk_shift: u32) -> TableSchemaDescriptor {
    let ver = version as u32;
    let cap = match version {
        NetSchemaVersion::V1 => 7,
        NetSchemaVersion::V2 => 8,
        NetSchemaVersion::V3 => 9,
    };
    let mut columns = Vec::with_capacity(cap);
    for &(id, name, kind, size) in &V1_COLUMN_SPECS {
        columns.push(build_column_descriptor(id, name, kind, size, ver));
    }
    if version >= NetSchemaVersion::V2 {
        let (id, name, kind, size) = V2_COLUMN_SPEC;
        columns.push(build_column_descriptor(id, name, kind, size, ver));
    }
    if version >= NetSchemaVersion::V3 {
        let (id, name, kind, size) = V3_COLUMN_SPEC;
        columns.push(build_column_descriptor(id, name, kind, size, ver));
    }
    TableSchemaDescriptor {
        kind_id: TcpConnKind::KIND_ID,
        kind_name: TcpConnKind::NAME.to_owned(),
        schema_version: ver,
        chunk_shift,
        header: ColumnDescriptor::header(ver),
        columns,
    }
}

/// Canonical Schema V1 descriptor using [`DEFAULT_TCP_TABLE_CHUNK_SHIFT`].
pub fn tcp_schema_v1() -> TableSchemaDescriptor {
    tcp_table_schema(NetSchemaVersion::V1, DEFAULT_TCP_TABLE_CHUNK_SHIFT)
}

/// Canonical Schema V2 descriptor using [`DEFAULT_TCP_TABLE_CHUNK_SHIFT`].
pub fn tcp_schema_v2() -> TableSchemaDescriptor {
    tcp_table_schema(NetSchemaVersion::V2, DEFAULT_TCP_TABLE_CHUNK_SHIFT)
}

/// Canonical Schema V3 descriptor using [`DEFAULT_TCP_TABLE_CHUNK_SHIFT`].
pub fn tcp_schema_v3() -> TableSchemaDescriptor {
    tcp_table_schema(NetSchemaVersion::V3, DEFAULT_TCP_TABLE_CHUNK_SHIFT)
}

// ============================================================================
// Validation & Row-Transform Helpers
// ============================================================================

fn validate_upgrade_envelope(
    source: &TableSchemaDescriptor,
    target: &TableSchemaDescriptor,
    expected_from: u32,
    expected_to: u32,
) -> Result<(), PersistError> {
    if source.kind_id != TcpConnKind::KIND_ID {
        return Err(PersistError::KindMismatch {
            expected: TcpConnKind::KIND_ID,
            found: source.kind_id,
        });
    }
    if target.kind_id != TcpConnKind::KIND_ID {
        return Err(PersistError::KindMismatch {
            expected: TcpConnKind::KIND_ID,
            found: target.kind_id,
        });
    }
    if source.chunk_shift != target.chunk_shift {
        return Err(PersistError::ChunkShiftMismatch {
            expected: target.chunk_shift,
            found: source.chunk_shift,
        });
    }
    if source.schema_version != expected_from || target.schema_version != expected_to {
        return Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: source.schema_version,
            to_version: target.schema_version,
            reason: format!(
                "expected tcp_conn schema transition v{expected_from} -> v{expected_to}"
            ),
        });
    }
    Ok(())
}

fn require_direct_source_col(
    source: &TableSchemaDescriptor,
    target: &TableSchemaDescriptor,
    dst_col: &ColumnDescriptor,
    expected_size: usize,
) -> Result<ColumnUpgradePlan, PersistError> {
    let Some(src_idx) = source.column_index_by_name(&dst_col.name) else {
        return Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: source.schema_version,
            to_version: target.schema_version,
            reason: format!("source schema missing required column `{}`", dst_col.name),
        });
    };
    let src_col = &source.columns[src_idx];
    let expected_u32 = expected_size as u32;
    if src_col.kind != dst_col.kind
        || src_col.elem_size != dst_col.elem_size
        || src_col.elem_stride != dst_col.elem_stride
        || dst_col.elem_size != expected_u32
        || dst_col.elem_stride != expected_u32
    {
        return Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: source.schema_version,
            to_version: target.schema_version,
            reason: format!(
                "column `{}` layout mismatch (src size/stride={}/{}, dst size/stride={}/{}, expected {expected_u32})",
                dst_col.name,
                src_col.elem_size,
                src_col.elem_stride,
                dst_col.elem_size,
                dst_col.elem_stride
            ),
        });
    }
    Ok(ColumnUpgradePlan::DirectFromSource {
        source_col_idx: src_idx,
    })
}

fn expected_base_size(name: &str) -> Option<usize> {
    match name {
        COL_CONN_TUPLE => Some(ConnTupleRow::SIZE),
        COL_TCP_HOT => Some(TcpHotRow::SIZE),
        COL_SACK_CUBIC_RACK => Some(SackCubicRackRow::SIZE),
        COL_BUF_META => Some(BufMetaRow::SIZE),
        COL_TIMERS => Some(TimersRow::SIZE),
        COL_TCP_OPTS => Some(TcpOptsRow::SIZE),
        COL_STATS => Some(StatsRow::SIZE),
        _ => None,
    }
}

fn require_source_column_size(
    source: &TableSchemaDescriptor,
    target: &TableSchemaDescriptor,
    name: &str,
    expected_size: usize,
) -> Result<(), PersistError> {
    let Some(src_col) = source.column_by_name(name) else {
        return Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: source.schema_version,
            to_version: target.schema_version,
            reason: format!("source schema missing `{name}` required for V3 RTT derivation"),
        });
    };
    if src_col.elem_size != expected_size as u32 {
        return Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: source.schema_version,
            to_version: target.schema_version,
            reason: format!(
                "source column `{name}` elem_size {} != expected {expected_size}",
                src_col.elem_size
            ),
        });
    }
    Ok(())
}

/// Derive a [`RttNsV3Row`] from `tcp_hot` + `sack_cubic_rack`, matching
/// `NetStackSnapshot::upgrade_to_latest` bit-for-bit.
fn derive_rtt_ns_v3_row(
    source_row: &SourceRowView<'_>,
    dst: &mut [u8],
) -> Result<(), PersistError> {
    if dst.len() != RttNsV3Row::SIZE {
        return Err(PersistError::CorruptImage(
            "rtt_ns_v3 destination slice length mismatch",
        ));
    }
    let hot_bytes = source_row
        .column_bytes_by_name(COL_TCP_HOT)
        .filter(|b| b.len() == TcpHotRow::SIZE)
        .ok_or(PersistError::CorruptImage(
            "missing or truncated tcp_hot column during rtt_ns_v3 transform",
        ))?;
    let warm_bytes = source_row
        .column_bytes_by_name(COL_SACK_CUBIC_RACK)
        .filter(|b| b.len() == SackCubicRackRow::SIZE)
        .ok_or(PersistError::CorruptImage(
            "missing or truncated sack_cubic_rack column during rtt_ns_v3 transform",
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

// ============================================================================
// TableSchemaUpgrade Implementations
// ============================================================================

/// Schema V1 -> V2 additive zero-default upgrade for `TcpConnKind` tables.
///
/// Maps all 7 V1 columns via [`ColumnUpgradePlan::DirectFromSource`] (preserving
/// zero-copy `MAP_PRIVATE`) and initializes `"ecn_telemetry_v2"` with
/// [`ColumnUpgradePlan::ZeroDefault`].
#[derive(Copy, Clone, Debug, Default)]
pub struct TcpV1ToV2Upgrade;

impl TableSchemaUpgrade for TcpV1ToV2Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        validate_upgrade_envelope(source, target, 1, 2)?;
        if source.columns.len() != V1_COLUMN_SPECS.len() {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V1 source columns, found {}",
                    V1_COLUMN_SPECS.len(),
                    source.columns.len()
                ),
            });
        }
        if target.columns.len() != V1_COLUMN_SPECS.len() + 1 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V2 target columns, found {}",
                    V1_COLUMN_SPECS.len() + 1,
                    target.columns.len()
                ),
            });
        }

        let mut plans = Vec::with_capacity(target.columns.len());
        let mut saw_ecn = false;
        for dst_col in &target.columns {
            if let Some(expected_sz) = expected_base_size(&dst_col.name) {
                plans.push(require_direct_source_col(
                    source,
                    target,
                    dst_col,
                    expected_sz,
                )?);
            } else if dst_col.name == COL_ECN_TELEMETRY_V2 {
                if dst_col.elem_size != EcnTelemetryV2Row::SIZE as u32
                    || dst_col.elem_stride != EcnTelemetryV2Row::SIZE as u32
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "target `{COL_ECN_TELEMETRY_V2}` size/stride {}/{} != expected {}",
                            dst_col.elem_size,
                            dst_col.elem_stride,
                            EcnTelemetryV2Row::SIZE
                        ),
                    });
                }
                saw_ecn = true;
                plans.push(ColumnUpgradePlan::ZeroDefault);
            } else {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: source.schema_version,
                    to_version: target.schema_version,
                    reason: format!("unexpected V2 target column `{}`", dst_col.name),
                });
            }
        }
        if !saw_ecn {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!("target schema missing `{COL_ECN_TELEMETRY_V2}`"),
            });
        }
        Ok(plans)
    }
}

/// Schema V2 -> V3 add-then-switch upgrade for `TcpConnKind` tables.
///
/// Maps all 8 V2 columns via [`ColumnUpgradePlan::DirectFromSource`] and
/// populates `"rtt_ns_v3"` via [`ColumnUpgradePlan::TransformRow`] from each
/// live row's `tcp_hot` (`srtt_us`, `rttvar_us`, `rto_us`) and
/// `sack_cubic_rack` (`rack_min_rtt_us`).
#[derive(Copy, Clone, Debug, Default)]
pub struct TcpV2ToV3Upgrade;

impl TableSchemaUpgrade for TcpV2ToV3Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        validate_upgrade_envelope(source, target, 2, 3)?;
        if source.columns.len() != V1_COLUMN_SPECS.len() + 1 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V2 source columns, found {}",
                    V1_COLUMN_SPECS.len() + 1,
                    source.columns.len()
                ),
            });
        }
        if target.columns.len() != V1_COLUMN_SPECS.len() + 2 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V3 target columns, found {}",
                    V1_COLUMN_SPECS.len() + 2,
                    target.columns.len()
                ),
            });
        }
        require_source_column_size(source, target, COL_TCP_HOT, TcpHotRow::SIZE)?;
        require_source_column_size(source, target, COL_SACK_CUBIC_RACK, SackCubicRackRow::SIZE)?;

        let mut plans = Vec::with_capacity(target.columns.len());
        let mut saw_rtt = false;
        for dst_col in &target.columns {
            if let Some(expected_sz) = expected_base_size(&dst_col.name) {
                plans.push(require_direct_source_col(
                    source,
                    target,
                    dst_col,
                    expected_sz,
                )?);
            } else if dst_col.name == COL_ECN_TELEMETRY_V2 {
                plans.push(require_direct_source_col(
                    source,
                    target,
                    dst_col,
                    EcnTelemetryV2Row::SIZE,
                )?);
            } else if dst_col.name == COL_RTT_NS_V3 {
                if dst_col.elem_size != RttNsV3Row::SIZE as u32
                    || dst_col.elem_stride != RttNsV3Row::SIZE as u32
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "target `{COL_RTT_NS_V3}` size/stride {}/{} != expected {}",
                            dst_col.elem_size,
                            dst_col.elem_stride,
                            RttNsV3Row::SIZE
                        ),
                    });
                }
                saw_rtt = true;
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: source.schema_version,
                    to_version: target.schema_version,
                    reason: format!("unexpected V3 target column `{}`", dst_col.name),
                });
            }
        }
        if !saw_rtt {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!("target schema missing `{COL_RTT_NS_V3}`"),
            });
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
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
        derive_rtt_ns_v3_row(source_row, dst)
    }
}

/// Direct two-hop Schema V1 -> V3 upgrade for `TcpConnKind` tables.
///
/// Maps all 7 V1 columns via [`ColumnUpgradePlan::DirectFromSource`],
/// zero-defaults `"ecn_telemetry_v2"`, and derives `"rtt_ns_v3"` via
/// [`ColumnUpgradePlan::TransformRow`] directly from the V1 source rows.
#[derive(Copy, Clone, Debug, Default)]
pub struct TcpV1ToV3Upgrade;

impl TableSchemaUpgrade for TcpV1ToV3Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        validate_upgrade_envelope(source, target, 1, 3)?;
        if source.columns.len() != V1_COLUMN_SPECS.len() {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V1 source columns, found {}",
                    V1_COLUMN_SPECS.len(),
                    source.columns.len()
                ),
            });
        }
        if target.columns.len() != V1_COLUMN_SPECS.len() + 2 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V3 target columns, found {}",
                    V1_COLUMN_SPECS.len() + 2,
                    target.columns.len()
                ),
            });
        }
        require_source_column_size(source, target, COL_TCP_HOT, TcpHotRow::SIZE)?;
        require_source_column_size(source, target, COL_SACK_CUBIC_RACK, SackCubicRackRow::SIZE)?;

        let mut plans = Vec::with_capacity(target.columns.len());
        let mut saw_ecn = false;
        let mut saw_rtt = false;
        for dst_col in &target.columns {
            if let Some(expected_sz) = expected_base_size(&dst_col.name) {
                plans.push(require_direct_source_col(
                    source,
                    target,
                    dst_col,
                    expected_sz,
                )?);
            } else if dst_col.name == COL_ECN_TELEMETRY_V2 {
                if dst_col.elem_size != EcnTelemetryV2Row::SIZE as u32
                    || dst_col.elem_stride != EcnTelemetryV2Row::SIZE as u32
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "target `{COL_ECN_TELEMETRY_V2}` size/stride {}/{} != expected {}",
                            dst_col.elem_size,
                            dst_col.elem_stride,
                            EcnTelemetryV2Row::SIZE
                        ),
                    });
                }
                saw_ecn = true;
                plans.push(ColumnUpgradePlan::ZeroDefault);
            } else if dst_col.name == COL_RTT_NS_V3 {
                if dst_col.elem_size != RttNsV3Row::SIZE as u32
                    || dst_col.elem_stride != RttNsV3Row::SIZE as u32
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "target `{COL_RTT_NS_V3}` size/stride {}/{} != expected {}",
                            dst_col.elem_size,
                            dst_col.elem_stride,
                            RttNsV3Row::SIZE
                        ),
                    });
                }
                saw_rtt = true;
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: source.schema_version,
                    to_version: target.schema_version,
                    reason: format!("unexpected V3 target column `{}`", dst_col.name),
                });
            }
        }
        if !saw_ecn || !saw_rtt {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "target V3 schema missing `{COL_ECN_TELEMETRY_V2}` or `{COL_RTT_NS_V3}`"
                ),
            });
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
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
        derive_rtt_ns_v3_row(source_row, dst)
    }
}

/// Pre-activation canary rollback (`V3 -> V2`) for `TcpConnKind` tables.
///
/// Validates the `V3 -> V2` envelope, delegates planning to
/// [`AdditiveZeroUpgrade::with_drop_unknown_columns(true)`], and verifies that
/// all 8 V2 columns map via [`ColumnUpgradePlan::DirectFromSource`] while
/// safely dropping `"rtt_ns_v3"`.
#[derive(Copy, Clone, Debug, Default)]
pub struct TcpV3ToV2RollbackUpgrade;

impl TableSchemaUpgrade for TcpV3ToV2RollbackUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        validate_upgrade_envelope(source, target, 3, 2)?;
        if source.column_by_name(COL_RTT_NS_V3).is_none() {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!("source V3 schema missing `{COL_RTT_NS_V3}`"),
            });
        }
        if target.column_by_name(COL_RTT_NS_V3).is_some() {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!("target V2 schema must not contain `{COL_RTT_NS_V3}`"),
            });
        }
        if target.columns.len() != V1_COLUMN_SPECS.len() + 1 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: format!(
                    "expected {} V2 target columns, found {}",
                    V1_COLUMN_SPECS.len() + 1,
                    target.columns.len()
                ),
            });
        }

        let plans = AdditiveZeroUpgrade::new()
            .with_drop_unknown_columns(true)
            .plan(source, target)?;
        if plans
            .iter()
            .any(|p| !matches!(p, ColumnUpgradePlan::DirectFromSource { .. }))
        {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: "V3 -> V2 rollback requires every V2 target column to exist in V3 source"
                    .to_owned(),
            });
        }
        Ok(plans)
    }
}

/// Return the [`TableSchemaUpgrade`] implementation for a supported
/// `NetSchemaVersion` transition (`V1 -> V2`, `V2 -> V3`, `V1 -> V3`, or
/// canary rollback `V3 -> V2`), or `None` for unsupported transitions (such as
/// `V3 -> V1`, `V2 -> V1`, or same-version no-ops).
pub fn tcp_upgrade_for(
    from: NetSchemaVersion,
    to: NetSchemaVersion,
) -> Option<Box<dyn TableSchemaUpgrade + Send + Sync>> {
    match (from, to) {
        (NetSchemaVersion::V1, NetSchemaVersion::V2) => Some(Box::new(TcpV1ToV2Upgrade)),
        (NetSchemaVersion::V2, NetSchemaVersion::V3) => Some(Box::new(TcpV2ToV3Upgrade)),
        (NetSchemaVersion::V1, NetSchemaVersion::V3) => Some(Box::new(TcpV1ToV3Upgrade)),
        (NetSchemaVersion::V3, NetSchemaVersion::V2) => Some(Box::new(TcpV3ToV2RollbackUpgrade)),
        _ => None,
    }
}

// ============================================================================
// Safe `rvisor-kernel-table` Backing Table & ShardSnapshot Adapter
// ============================================================================

/// Safe, `#![forbid(unsafe_code)]` [`Table<TcpConnKind>`] holding all persisted
/// TCP columns for a given [`NetSchemaVersion`] plus a non-persisted per-row
/// [`LockColumn`] at [`LockLevel::PipeOrSocket`].
///
/// Every persisted column uses `[u8; N]` (`DirectMapSafe + Plain`), so
/// `table.schema_descriptor() == tcp_table_schema(version, config.chunk_shift)`
/// and all unchanged columns are eligible for zero-copy `MAP_PRIVATE` restore.
pub struct TcpConnTable {
    pub version: NetSchemaVersion,
    pub table: Table<TcpConnKind>,
    pub row_lock: LockColumn<TcpConnKind>,
    pub conn_tuple: FrozenColumn<TcpConnKind, [u8; ConnTupleRow::SIZE]>,
    pub tcp_hot: GuardedColumn<TcpConnKind, [u8; TcpHotRow::SIZE]>,
    pub sack_cubic_rack: GuardedColumn<TcpConnKind, [u8; SackCubicRackRow::SIZE]>,
    pub buf_meta: GuardedColumn<TcpConnKind, [u8; BufMetaRow::SIZE]>,
    pub timers: GuardedColumn<TcpConnKind, [u8; TimersRow::SIZE]>,
    pub tcp_opts: GuardedColumn<TcpConnKind, [u8; TcpOptsRow::SIZE]>,
    pub stats: GuardedColumn<TcpConnKind, [u8; StatsRow::SIZE]>,
    pub ecn_telemetry_v2: Option<GuardedColumn<TcpConnKind, [u8; EcnTelemetryV2Row::SIZE]>>,
    pub rtt_ns_v3: Option<GuardedColumn<TcpConnKind, [u8; RttNsV3Row::SIZE]>>,
}

impl TcpConnTable {
    /// Construct an empty [`TcpConnTable`] with the canonical columns for `version`.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        version: NetSchemaVersion,
        config: TableConfig,
    ) -> Result<Self, HostError> {
        let table = Table::with_schema_version(quiescence, config, version as u32);
        let row_lock = table.add_lock_column(LockLevel::PipeOrSocket)?;
        let domain = row_lock.domain();

        let conn_tuple = table.add_named_frozen_column(COL_CONN_TUPLE)?;
        let tcp_hot = table.add_named_guarded_column(COL_TCP_HOT, domain)?;
        let sack_cubic_rack = table.add_named_guarded_column(COL_SACK_CUBIC_RACK, domain)?;
        let buf_meta = table.add_named_guarded_column(COL_BUF_META, domain)?;
        let timers = table.add_named_guarded_column(COL_TIMERS, domain)?;
        let tcp_opts = table.add_named_guarded_column(COL_TCP_OPTS, domain)?;
        let stats = table.add_named_guarded_column(COL_STATS, domain)?;

        let ecn_telemetry_v2 = if version >= NetSchemaVersion::V2 {
            Some(table.add_named_guarded_column(COL_ECN_TELEMETRY_V2, domain)?)
        } else {
            None
        };
        let rtt_ns_v3 = if version >= NetSchemaVersion::V3 {
            Some(table.add_named_guarded_column(COL_RTT_NS_V3, domain)?)
        } else {
            None
        };

        Ok(Self {
            version,
            table,
            row_lock,
            conn_tuple,
            tcp_hot,
            sack_cubic_rack,
            buf_meta,
            timers,
            tcp_opts,
            stats,
            ecn_telemetry_v2,
            rtt_ns_v3,
        })
    }

    /// Read and decode the frozen [`ConnTupleRow`] for `handle`.
    pub fn read_conn_tuple(
        &self,
        handle: Handle<TcpConnKind>,
        thread: &RegisteredThread,
    ) -> Option<ConnTupleRow> {
        let pin = thread.pin();
        let raw = self.conn_tuple.get(&pin, &self.table, handle)?;
        Some(ConnTupleRow::decode(raw))
    }

    /// Read and decode the guarded [`TcpHotRow`] for `handle`.
    pub fn read_tcp_hot(&self, handle: Handle<TcpConnKind>) -> Option<TcpHotRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(TcpHotRow::decode(guard.read(&self.tcp_hot)))
    }

    /// Read and decode the guarded [`SackCubicRackRow`] for `handle`.
    pub fn read_sack_cubic_rack(&self, handle: Handle<TcpConnKind>) -> Option<SackCubicRackRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(SackCubicRackRow::decode(guard.read(&self.sack_cubic_rack)))
    }

    /// Read and decode the guarded [`BufMetaRow`] for `handle`.
    pub fn read_buf_meta(&self, handle: Handle<TcpConnKind>) -> Option<BufMetaRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(BufMetaRow::decode(guard.read(&self.buf_meta)))
    }

    /// Read and decode the guarded [`TimersRow`] for `handle`.
    pub fn read_timers(&self, handle: Handle<TcpConnKind>) -> Option<TimersRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(TimersRow::decode(guard.read(&self.timers)))
    }

    /// Read and decode the guarded [`TcpOptsRow`] for `handle`.
    pub fn read_tcp_opts(&self, handle: Handle<TcpConnKind>) -> Option<TcpOptsRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(TcpOptsRow::decode(guard.read(&self.tcp_opts)))
    }

    /// Read and decode the guarded [`StatsRow`] for `handle`.
    pub fn read_stats(&self, handle: Handle<TcpConnKind>) -> Option<StatsRow> {
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(StatsRow::decode(guard.read(&self.stats)))
    }

    /// Read and decode the guarded [`EcnTelemetryV2Row`] for `handle` (`None` on V1 tables).
    pub fn read_ecn_v2(&self, handle: Handle<TcpConnKind>) -> Option<EcnTelemetryV2Row> {
        let col = self.ecn_telemetry_v2.as_ref()?;
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(EcnTelemetryV2Row::decode(guard.read(col)))
    }

    /// Update the guarded [`EcnTelemetryV2Row`] for `handle` (returns `false` if V1 or stale).
    pub fn write_ecn_v2(&self, handle: Handle<TcpConnKind>, row: EcnTelemetryV2Row) -> bool {
        let Some(col) = self.ecn_telemetry_v2.as_ref() else {
            return false;
        };
        let Some(mut guard) = self.row_lock.write(&self.table, handle) else {
            return false;
        };
        row.encode(guard.write(col));
        true
    }

    /// Read and decode the guarded [`RttNsV3Row`] for `handle` (`None` on V1/V2 tables).
    pub fn read_rtt_v3(&self, handle: Handle<TcpConnKind>) -> Option<RttNsV3Row> {
        let col = self.rtt_ns_v3.as_ref()?;
        let guard = self.row_lock.read(&self.table, handle)?;
        Some(RttNsV3Row::decode(guard.read(col)))
    }
}

fn copy_fixed<const N: usize>(src: &[u8]) -> Result<[u8; N], PersistError> {
    src.try_into()
        .map_err(|_| PersistError::CorruptImage("shard snapshot column row width mismatch"))
}

/// Result of exporting a [`ShardSnapshot`] into a [`TcpConnTable`]:
/// the quiesced table plus `(shard_slot_index, Handle<TcpConnKind>)` mappings.
pub type ExportedShardTable = (TcpConnTable, Vec<(u32, Handle<TcpConnKind>)>);

/// Export all live connection rows from a [`ShardSnapshot`] into a real
/// Schema V1 [`TcpConnTable`], returning the quiesced table alongside
/// `(shard_slot_index, Handle<TcpConnKind>)` pairs for every live row.
pub fn export_shard_to_table_v1(
    shard: &ShardSnapshot,
    quiescence: Arc<QuiescenceDomain>,
    thread: &mut RegisteredThread,
    config: TableConfig,
) -> Result<ExportedShardTable, PersistError> {
    let map_snap_err = |_| PersistError::CorruptImage("failed to restore shard snapshot column");
    let headers = ColumnStore::<4>::restore_from_pages(&shard.headers).map_err(map_snap_err)?;
    let tuples = ColumnStore::<{ ConnTupleRow::SIZE }>::restore_from_pages(&shard.tuples)
        .map_err(map_snap_err)?;
    let hot =
        ColumnStore::<{ TcpHotRow::SIZE }>::restore_from_pages(&shard.hot).map_err(map_snap_err)?;
    let warm =
        ColumnStore::<{ SackCubicRackRow::SIZE }>::restore_from_pages(&shard.sack_cubic_rack)
            .map_err(map_snap_err)?;
    let buf_meta = ColumnStore::<{ BufMetaRow::SIZE }>::restore_from_pages(&shard.buf_meta)
        .map_err(map_snap_err)?;
    let timers = ColumnStore::<{ TimersRow::SIZE }>::restore_from_pages(&shard.timers)
        .map_err(map_snap_err)?;
    let opts = ColumnStore::<{ TcpOptsRow::SIZE }>::restore_from_pages(&shard.opts)
        .map_err(map_snap_err)?;
    let stats = ColumnStore::<{ StatsRow::SIZE }>::restore_from_pages(&shard.stats)
        .map_err(map_snap_err)?;

    let conn_table = TcpConnTable::new(quiescence, NetSchemaVersion::V1, config)?;
    let mut handles = Vec::with_capacity(shard.live_connections);

    for idx in 0..(shard.next_slot as usize) {
        let gen_word = u32::from_le_bytes(copy_fixed::<4>(headers.row_bytes(idx))?);
        if (gen_word & 1) == 0 {
            continue;
        }
        let mut draft = conn_table.table.alloc_draft(thread)?;
        conn_table
            .conn_tuple
            .init(&mut draft, copy_fixed(tuples.row_bytes(idx))?);
        conn_table
            .tcp_hot
            .init(&mut draft, copy_fixed(hot.row_bytes(idx))?);
        conn_table
            .sack_cubic_rack
            .init(&mut draft, copy_fixed(warm.row_bytes(idx))?);
        conn_table
            .buf_meta
            .init(&mut draft, copy_fixed(buf_meta.row_bytes(idx))?);
        conn_table
            .timers
            .init(&mut draft, copy_fixed(timers.row_bytes(idx))?);
        conn_table
            .tcp_opts
            .init(&mut draft, copy_fixed(opts.row_bytes(idx))?);
        conn_table
            .stats
            .init(&mut draft, copy_fixed(stats.row_bytes(idx))?);
        let handle = draft.publish();
        handles.push((idx as u32, handle));
    }

    conn_table.table.flush_for_snapshot(thread);
    Ok((conn_table, handles))
}

/// Read the V3 nanosecond RTT column row for `handle` from a [`TcpConnTable`].
pub fn read_v3_rtt_column(
    conn_table: &TcpConnTable,
    handle: Handle<TcpConnKind>,
) -> Option<RttNsV3Row> {
    conn_table.read_rtt_v3(handle)
}
