#![forbid(unsafe_code)]

//! Schema upgrade registry, multi-hop migration chaining, build compatibility
//! enforcement, and deterministic table schema digesting (Package S1).
//!
//! Wraps `rvisor-kernel-table`'s [`TableSchemaUpgrade`] and
//! [`AdditiveZeroUpgrade`] hooks, allowing upgrades to be registered per
//! `(table_name, from_schema_epoch)` and chained cleanly across multiple epochs
//! (`v1 -> v2 -> v3`) while preserving zero-copy `DirectFromSource` mapping for
//! unchanged columns.

mod activation;
mod chain;
mod registry;
mod step;

#[cfg(doc)]
use rvisor_kernel_table::{AdditiveZeroUpgrade, TableSchemaUpgrade};
use rvisor_kernel_table::{ColumnDescriptor, TableSchemaDescriptor};

pub use activation::{
    SchemaActivationPlan, SchemaActivationState, SchemaActivationTransition, SchemaHopSummary,
    SchemaMigrationAudit, SchemaPhase,
};
pub use registry::SchemaRegistry;
pub use step::{MigrationRowView, MultiHopSchemaStep};

pub(crate) use chain::OfflineChainExecutor;
pub(crate) use step::{RegisteredStep, RegisteredUpgradeKind};

/// Compute a deterministic 64-bit FNV-1a digest over a table's persisted schema
/// descriptor (used in [`crate::TableImageRef::schema_digest`]).
pub fn table_schema_digest(schema: &TableSchemaDescriptor) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut h = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
    };

    feed(&schema.kind_id.to_le_bytes());
    feed(&(schema.kind_name.len() as u32).to_le_bytes());
    feed(schema.kind_name.as_bytes());
    feed(&schema.schema_version.to_le_bytes());
    feed(&schema.chunk_shift.to_le_bytes());
    feed_column(&mut feed, &schema.header);
    feed(&(schema.columns.len() as u32).to_le_bytes());
    for col in &schema.columns {
        feed_column(&mut feed, col);
    }

    if h == 0 { 1 } else { h }
}

fn feed_column(feed: &mut impl FnMut(&[u8]), col: &ColumnDescriptor) {
    feed(&col.column_id.to_le_bytes());
    feed(&(col.name.len() as u32).to_le_bytes());
    feed(col.name.as_bytes());
    feed(&[col.kind as u8]);
    feed(&col.elem_size.to_le_bytes());
    feed(&col.elem_stride.to_le_bytes());
    feed(&col.schema_version.to_le_bytes());
    feed(&[u8::from(col.persisted), u8::from(col.direct_map_compatible)]);
}
