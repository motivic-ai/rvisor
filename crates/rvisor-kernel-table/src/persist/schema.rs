//! Column classification and table schema descriptors for persistence.

use super::PersistError;

/// Classification of every column kind attached to a [`crate::Table<K>`].
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ColumnKind {
    /// Built-in 4-byte generation-only [`crate::Header`] column.
    Header = 0,
    /// Lock-free [`crate::AtomicColumn`].
    Atomic = 1,
    /// Lock-protected [`crate::GuardedColumn`].
    Guarded = 2,
    /// Container-owned [`crate::ContainerGuardedColumn`].
    ContainerGuarded = 3,
    /// Either-or-both [`crate::DualGuardedColumn`].
    DualGuarded = 4,
    /// Container ownership [`crate::OwnerColumn`].
    Owner = 5,
    /// Task-private [`crate::OwnershipColumn`] (`Running`/`Parked`/`Claimed`).
    Ownership = 6,
    /// Task-private [`crate::PrivateColumn`].
    Private = 7,
    /// Immutable-after-publish [`crate::FrozenColumn`].
    Frozen = 8,
    /// Dense 4-byte per-row [`crate::LockColumn`] — **never persisted**.
    LockDense = 9,
    /// Cache-line-padded 64-byte per-row [`crate::LockColumn`] — **never persisted**.
    LockPadded = 10,
}

impl ColumnKind {
    /// Returns `true` if columns of this kind are persisted in snapshots.
    ///
    /// [`ColumnKind::LockDense`] and [`ColumnKind::LockPadded`] always return `false`.
    #[inline]
    pub const fn is_persisted(self) -> bool {
        !matches!(self, Self::LockDense | Self::LockPadded)
    }

    /// Returns `true` if this kind is a per-row lock column.
    #[inline]
    pub const fn is_lock(self) -> bool {
        matches!(self, Self::LockDense | Self::LockPadded)
    }

    #[inline]
    pub(crate) fn from_u8(v: u8) -> Result<Self, PersistError> {
        match v {
            0 => Ok(Self::Header),
            1 => Ok(Self::Atomic),
            2 => Ok(Self::Guarded),
            3 => Ok(Self::ContainerGuarded),
            4 => Ok(Self::DualGuarded),
            5 => Ok(Self::Owner),
            6 => Ok(Self::Ownership),
            7 => Ok(Self::Private),
            8 => Ok(Self::Frozen),
            9 => Ok(Self::LockDense),
            10 => Ok(Self::LockPadded),
            _ => Err(PersistError::CorruptImage("unknown ColumnKind tag")),
        }
    }
}

/// Optional explicit metadata supplied when attaching a named column to a
/// [`crate::Table<K>`].
///
/// Accepts `&str` or `String` directly via [`From`], or can be customized with
/// [`ColumnSpec::with_id`] and [`ColumnSpec::with_version`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub id: Option<u32>,
    pub schema_version: Option<u32>,
}

impl ColumnSpec {
    /// Construct a column specification with `name`, auto-assigned ID, and the
    /// owning table's `schema_version`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            id: None,
            schema_version: None,
        }
    }

    /// Override the numeric column ID.
    pub fn with_id(mut self, id: u32) -> Self {
        self.id = Some(id);
        self
    }

    /// Override the per-column schema version.
    pub fn with_version(mut self, schema_version: u32) -> Self {
        self.schema_version = Some(schema_version);
        self
    }
}

impl From<&str> for ColumnSpec {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for ColumnSpec {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

/// Deterministic persistence descriptor carried by every column registered on a
/// [`crate::Table<K>`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnDescriptor {
    /// Deterministic numeric column identifier within its table.
    pub column_id: u32,
    /// Human-readable stable column name (used by schema descriptors and
    /// upgrade steps).
    pub name: String,
    /// Column access/synchronization kind.
    pub kind: ColumnKind,
    /// Deterministic serialized row width in bytes (`PLAIN_SIZE`).
    pub elem_size: u32,
    /// In-memory row stride in bytes (`size_of::<T>()`, e.g., `64` for
    /// `CachePadded<AtomicU32>`).
    pub elem_stride: u32,
    /// Column schema version.
    pub schema_version: u32,
    /// Whether this column is persisted in table snapshots (`false` for all
    /// [`crate::LockColumn`]s).
    pub persisted: bool,
    /// Whether placing `elem_size` LE bytes at offset `0` of a zeroed
    /// `elem_stride` slot is bit-identical to in-memory layout (eligible for
    /// zero-copy `Host::map_readonly_private`).
    pub direct_map_compatible: bool,
}

impl ColumnDescriptor {
    /// Built-in descriptor for a table's 4-byte generation [`crate::Header`]
    /// column.
    pub fn header(schema_version: u32) -> Self {
        Self {
            column_id: 0,
            name: "__header".to_owned(),
            kind: ColumnKind::Header,
            elem_size: 4,
            elem_stride: 4,
            schema_version,
            persisted: true,
            direct_map_compatible: cfg!(target_endian = "little"),
        }
    }
}

/// Table-level schema descriptor embedded in every snapshot and exposed to
/// `rvisor-warden-snapshot` (`S1` / `X1`) for version validation and schema
/// upgrade steps.
///
/// Only persisted columns appear in [`Self::columns`] — [`crate::LockColumn`]s
/// are never persisted and never form part of snapshot schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSchemaDescriptor {
    /// [`rvisor_kernel_core::ObjectKind::KIND_ID`].
    pub kind_id: u16,
    /// [`rvisor_kernel_core::ObjectKind::NAME`].
    pub kind_name: String,
    /// Table schema version (default `1`).
    pub schema_version: u32,
    /// `log2(slots_per_chunk)`.
    pub chunk_shift: u32,
    /// Built-in generation-only [`crate::Header`] column descriptor.
    pub header: ColumnDescriptor,
    /// Persisted attached data columns in deterministic registration order.
    /// Never includes [`crate::LockColumn`]s.
    pub columns: Vec<ColumnDescriptor>,
}

impl TableSchemaDescriptor {
    /// Slots per chunk (`1 << chunk_shift`).
    #[inline]
    pub const fn chunk_len(&self) -> usize {
        1usize << self.chunk_shift
    }

    /// Look up a persisted column descriptor by `name`.
    pub fn column_by_name(&self, name: &str) -> Option<&ColumnDescriptor> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// Look up a persisted column index in [`Self::columns`] by `name`.
    pub fn column_index_by_name(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Validate that `snapshot` matches `self` (target) with exact schema
    /// equality (same kind, chunk_shift, schema_version, and every persisted
    /// column descriptor).
    pub fn validate_exact_match(&self, snapshot: &Self) -> Result<(), PersistError> {
        if self.kind_id != snapshot.kind_id {
            return Err(PersistError::KindMismatch {
                expected: self.kind_id,
                found: snapshot.kind_id,
            });
        }
        if self.chunk_shift != snapshot.chunk_shift {
            return Err(PersistError::ChunkShiftMismatch {
                expected: self.chunk_shift,
                found: snapshot.chunk_shift,
            });
        }
        if self.schema_version != snapshot.schema_version {
            return Err(PersistError::SchemaVersionMismatch {
                expected: self.schema_version,
                found: snapshot.schema_version,
            });
        }
        if self.columns.len() != snapshot.columns.len() {
            return Err(PersistError::ColumnSchemaMismatch {
                detail: format!(
                    "expected {} persisted columns, snapshot has {}",
                    self.columns.len(),
                    snapshot.columns.len()
                ),
            });
        }
        for (idx, (expected, found)) in self.columns.iter().zip(&snapshot.columns).enumerate() {
            if expected.name != found.name
                || expected.kind != found.kind
                || expected.elem_size != found.elem_size
                || expected.elem_stride != found.elem_stride
                || expected.schema_version != found.schema_version
            {
                return Err(PersistError::ColumnSchemaMismatch {
                    detail: format!(
                        "column #{idx} mismatch: expected ({}, {:?}, size={}, stride={}, v{}), \
                         found ({}, {:?}, size={}, stride={}, v{})",
                        expected.name,
                        expected.kind,
                        expected.elem_size,
                        expected.elem_stride,
                        expected.schema_version,
                        found.name,
                        found.kind,
                        found.elem_size,
                        found.elem_stride,
                        found.schema_version
                    ),
                });
            }
        }
        Ok(())
    }
}
