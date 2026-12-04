//! Signed binary data grant (`DataGrant`) authorizing a single job placement to
//! access a bounded set of objects in `rvisor-infra-data`.
//!
//! One current binary encoding (`RVDG`, version `2`, little-endian, zero implicit
//! padding). The API signs the bytes with Ed25519 over [`DATA_GRANT_DOMAIN`]
//! followed by the encoded signed bytes; the warden and `rvisor-infra-data` decode
//! and verify them via `rvisor-infra-svid`.
//!
//! # Who may present a grant
//!
//! [`DataGrant::holder`] is the SPIFFE identity of the worker the grant was issued to, as
//! the API authenticated it. The data service compares it byte for byte with the identity
//! of the connection that presents the grant, so a grant is of no use to another worker.
//! It names the identity and not a certificate: a rotated certificate presents as before.
//! `worker_id` stays for the record; nothing can check it against a connection, since a
//! worker's certificate exists before the join that assigns the number.
//!
//! # Operation bits per object kind
//!
//! Each [`DataGrantEntry`] carries an `ops: u8` bitmask using bits 0, 1, and 2:
//!
//! | kind | wire value | bit 0 ([`DATA_GRANT_OP_READ`]) | bit 1 ([`DATA_GRANT_OP_WRITE`]) |
//! |---|---|---|---|
//! | `Ring` | `1` | `FETCH`: `RingFetch`, `RingSeek` | `APPEND`: `RingAppend` |
//! | `Queue` | `2` | `GET`: `QueueGet`, `QueueAck`, `QueueNack`, `QueuePeek` | `PUT`: `QueuePut` |
//! | `Dict` | `3` | `READ`: `DictGet`, `DictKeys`, `DictScan`, `DictLen` | `WRITE`: `DictPut`, `DictDelete`, `DictCas`, `DictTx`, `DictClear` |
//! | `Counter` | `4` | `READ`: `CounterGet` | `WRITE`: `CounterAdd`, `CounterSet`, `CounterCas` |
//! | `Lock`, `RLock`, `RWLock` | `5`, `6`, `7` | `CHECK`: `LockCheck` | `HOLD`: `LockAcquire`, `LockRelease`, `LockRenew` |
//! | `Future` | `8` | `AWAIT`: `FutureAwait`, `FutureSubscribe`, `FutureAckNotification` | `RESOLVE`: `FutureResolve` |
//!
//! `RingStats` and `QueueStats` are allowed by either bit 0 or bit 1 of an entry
//! for that object. Bit 2 ([`DATA_GRANT_OP_DELETE`]) allows `DeleteObject` for any
//! kind.

use core::ops::RangeInclusive;

use crate::WireError;
use crate::ids::{Attempt, JobId, PlacementEpoch, WorkerId};

/// Magic bytes prefixing every encoded [`DataGrant`] (`"RVDG"`).
pub const DATA_GRANT_MAGIC: [u8; 4] = *b"RVDG";

/// Current and only supported [`DataGrant`] wire version.
pub const DATA_GRANT_VERSION: u16 = 2;

/// Domain separation prefix prepended to the signed bytes before Ed25519 signing. It names
/// what the signature is for and does not move with [`DATA_GRANT_VERSION`], which is itself
/// in the signed bytes.
pub const DATA_GRANT_DOMAIN: &[u8] = b"rvisor.data-grant.v1";

/// Length in bytes of the trailing Ed25519 signature.
pub const DATA_GRANT_SIGNATURE_LEN: usize = 64;

/// Maximum UTF-8 byte length of [`DataGrant::audience`] (`1..=128`).
pub const MAX_DATA_GRANT_AUDIENCE_LEN: usize = 128;

/// Maximum UTF-8 byte length of [`DataGrant::namespace`] (`1..=255`).
pub const MAX_DATA_GRANT_NAMESPACE_LEN: usize = 255;

/// Maximum byte length of [`DataGrant::holder`] (`1..=255`).
pub const MAX_DATA_GRANT_HOLDER_LEN: usize = 255;

/// What every [`DataGrant::holder`] starts with: it is a whole SPIFFE URI, with its trust
/// domain, never the path alone.
pub const DATA_GRANT_HOLDER_SCHEME: &str = "spiffe://";

/// Maximum number of [`DataGrantEntry`] items carried by one [`DataGrant`].
pub const MAX_DATA_GRANT_ENTRIES: usize = 64;

/// Fixed wire size in bytes of one [`DataGrantEntry`] (`object_id: u64` + `kind: u8` + `ops: u8`).
pub const DATA_GRANT_ENTRY_WIRE_LEN: usize = 10;

/// Fixed header size in bytes before the variable-length `audience` field.
///
/// Layout (little-endian):
/// - `0..4`: magic (`"RVDG"`)
/// - `4..6`: `version: u16` (`2`)
/// - `6..10`: `kid: u32`
/// - `10..20`: `job_id: [u8; 10]` ([`JobId`])
/// - `20..28`: `incarnation: u64`
/// - `28..32`: `attempt: u32` ([`Attempt`])
/// - `32..40`: `epoch: u64` ([`PlacementEpoch`])
/// - `40..48`: `worker_id: u64` ([`WorkerId`])
/// - `48..56`: `not_after_unix_ms: u64`
/// - `56..58`: `ephemeral_kinds: u16`
pub const DATA_GRANT_FIXED_HEADER_LEN: usize = 4 + 2 + 4 + JobId::WIRE_LEN + 8 + 4 + 8 + 8 + 8 + 2;

/// Maximum byte length of the signed portion of a [`DataGrant`] (excluding the signature).
pub const MAX_DATA_GRANT_SIGNED_LEN: usize = DATA_GRANT_FIXED_HEADER_LEN
    + 1
    + MAX_DATA_GRANT_AUDIENCE_LEN
    + 1
    + MAX_DATA_GRANT_NAMESPACE_LEN
    + 1
    + MAX_DATA_GRANT_HOLDER_LEN
    + 1
    + MAX_DATA_GRANT_ENTRIES * DATA_GRANT_ENTRY_WIRE_LEN;

/// Maximum total byte length of a signed [`DataGrant`] (`signed_bytes || signature`).
pub const MAX_DATA_GRANT_LEN: usize = MAX_DATA_GRANT_SIGNED_LEN + DATA_GRANT_SIGNATURE_LEN;

/// Lowest known `rvisor-infra-data` `ObjectKind` wire value (`Ring = 1`).
pub const MIN_DATA_OBJECT_KIND: u8 = 1;

/// Highest known `rvisor-infra-data` `ObjectKind` wire value (`Future = 8`).
pub const MAX_DATA_OBJECT_KIND: u8 = 8;

/// Inclusive range of known `rvisor-infra-data` `ObjectKind` wire values (`1..=8`).
pub const DATA_GRANT_KIND_RANGE: RangeInclusive<u8> = MIN_DATA_OBJECT_KIND..=MAX_DATA_OBJECT_KIND;

/// Bitmask of all valid bits in [`DataGrant::ephemeral_kinds`] (bits `1..=8`).
pub const DATA_GRANT_EPHEMERAL_KINDS_MASK: u16 = ((1u16 << (MAX_DATA_OBJECT_KIND + 1)) - 1) & !1;

/// Operation bit 0 (`0x01`): `FETCH` (`Ring`), `GET` (`Queue`), `READ` (`Dict`/`Counter`),
/// `CHECK` (`Lock`/`RLock`/`RWLock`), `AWAIT` (`Future`).
pub const DATA_GRANT_OP_READ: u8 = 1 << 0;

/// Operation bit 1 (`0x02`): `APPEND` (`Ring`), `PUT` (`Queue`), `WRITE` (`Dict`/`Counter`),
/// `HOLD` (`Lock`/`RLock`/`RWLock`), `RESOLVE` (`Future`).
pub const DATA_GRANT_OP_WRITE: u8 = 1 << 1;

/// Operation bit 2 (`0x04`): `DELETE` (`DeleteObject`), valid for any object kind.
pub const DATA_GRANT_OP_DELETE: u8 = 1 << 2;

/// Bitmask of all defined [`DataGrantEntry::ops`] bits.
pub const DATA_GRANT_OPS_MASK: u8 = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE;

/// Returns `true` if `kind` is a known `rvisor-infra-data` `ObjectKind` wire value.
pub const fn is_valid_data_object_kind(kind: u8) -> bool {
    kind >= MIN_DATA_OBJECT_KIND && kind <= MAX_DATA_OBJECT_KIND
}

/// One per-object permission entry inside a [`DataGrant`].
///
/// Wire layout (10 bytes, little-endian):
/// - `0..8`: `object_id: u64` (non-zero)
/// - `8..9`: `kind: u8` (within [`DATA_GRANT_KIND_RANGE`])
/// - `9..10`: `ops: u8` (non-zero subset of [`DATA_GRANT_OPS_MASK`])
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct DataGrantEntry {
    /// Target data object identifier (non-zero).
    pub object_id: u64,
    /// Wire value of `rvisor-infra-data`'s `ObjectKind` (`1..=8`).
    pub kind: u8,
    /// Non-zero bitmask of [`DATA_GRANT_OP_READ`], [`DATA_GRANT_OP_WRITE`], and
    /// [`DATA_GRANT_OP_DELETE`].
    pub ops: u8,
}

impl DataGrantEntry {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = DATA_GRANT_ENTRY_WIRE_LEN;

    /// Construct a [`DataGrantEntry`].
    pub const fn new(object_id: u64, kind: u8, ops: u8) -> Self {
        Self {
            object_id,
            kind,
            ops,
        }
    }

    /// Validate that `object_id` is non-zero, `kind` is a known object kind wire value,
    /// and `ops` is non-zero with no unknown bits set.
    pub const fn validate(self) -> Result<(), WireError> {
        if self.object_id == 0 {
            return Err(WireError::InvalidField("data_grant.entry.object_id"));
        }
        if !is_valid_data_object_kind(self.kind) {
            return Err(WireError::InvalidDiscriminant {
                field: "data_grant.entry.kind",
                value: self.kind as u64,
            });
        }
        if self.ops == 0 {
            return Err(WireError::InvalidField("data_grant.entry.ops"));
        }
        if (self.ops & !DATA_GRANT_OPS_MASK) != 0 {
            return Err(WireError::NonZeroReserved("data_grant.entry.ops"));
        }
        Ok(())
    }
}

/// Signed capability record binding a job placement to a bounded set of data objects.
///
/// Wire layout (little-endian, zero implicit padding):
/// - `0..4`: magic (`"RVDG"`)
/// - `4..6`: `version: u16` (`2`)
/// - `6..10`: `kid: u32`
/// - `10..20`: `job_id: [u8; 10]` ([`JobId::to_le_bytes`])
/// - `20..28`: `incarnation: u64` (non-zero)
/// - `28..32`: `attempt: u32` ([`Attempt`])
/// - `32..40`: `epoch: u64` ([`PlacementEpoch`])
/// - `40..48`: `worker_id: u64` ([`WorkerId`])
/// - `48..56`: `not_after_unix_ms: u64` (non-zero)
/// - `56..58`: `ephemeral_kinds: u16` (subset of [`DATA_GRANT_EPHEMERAL_KINDS_MASK`])
/// - `58..`: `audience`: `u8` length (`1..=128`), then UTF-8 bytes
/// - next: `namespace`: `u8` length (`1..=255`), then UTF-8 bytes
/// - next: `holder`: `u8` length (`1..=255`), then UTF-8 bytes starting with `spiffe://`
/// - next: `entry_count: u8` (`0..=64`)
/// - next: `entries`: `entry_count` × 10-byte [`DataGrantEntry`], strictly ascending by `(object_id, kind)`
/// - final 64 bytes (outside signed bytes): Ed25519 signature over `DATA_GRANT_DOMAIN || signed_bytes`
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataGrant {
    /// Signing key rotation identifier.
    pub kid: u32,
    /// Job this grant is bound to.
    pub job_id: JobId,
    /// Job incarnation (non-zero; increments across stop/resume).
    pub incarnation: u64,
    /// Placement attempt counter.
    pub attempt: Attempt,
    /// Placement epoch (fences superseded placements together with `incarnation`).
    pub epoch: PlacementEpoch,
    /// Worker holding the placement.
    pub worker_id: WorkerId,
    /// Expiry timestamp in UTC Unix milliseconds (non-zero; valid while `now <= not_after_unix_ms`).
    pub not_after_unix_ms: u64,
    /// Bitmask of object kinds the job may create as ephemeral objects (bit `k` = wire kind `k`).
    pub ephemeral_kinds: u16,
    /// Target data service audience (1..=128 UTF-8 bytes).
    pub audience: String,
    /// Data namespace (1..=255 UTF-8 bytes).
    pub namespace: String,
    /// SPIFFE URI of the worker that may present this grant (1..=255 bytes, starting with
    /// [`DATA_GRANT_HOLDER_SCHEME`]), as the issuer authenticated it.
    pub holder: String,
    /// Per-object grants, strictly ascending by `(object_id, kind)` (0..=64 entries).
    pub entries: Vec<DataGrantEntry>,
}

impl DataGrant {
    /// Validate all grant invariants without encoding.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.incarnation == 0 {
            return Err(WireError::InvalidField("data_grant.incarnation"));
        }
        if self.not_after_unix_ms == 0 {
            return Err(WireError::InvalidField("data_grant.not_after_unix_ms"));
        }
        if (self.ephemeral_kinds & !DATA_GRANT_EPHEMERAL_KINDS_MASK) != 0 {
            return Err(WireError::NonZeroReserved("data_grant.ephemeral_kinds"));
        }
        if self.audience.is_empty() || self.audience.len() > MAX_DATA_GRANT_AUDIENCE_LEN {
            return Err(WireError::InvalidField("data_grant.audience"));
        }
        if self.namespace.is_empty() || self.namespace.len() > MAX_DATA_GRANT_NAMESPACE_LEN {
            return Err(WireError::InvalidField("data_grant.namespace"));
        }
        if self.holder.len() > MAX_DATA_GRANT_HOLDER_LEN
            || !self.holder.starts_with(DATA_GRANT_HOLDER_SCHEME)
            || self.holder.len() == DATA_GRANT_HOLDER_SCHEME.len()
        {
            return Err(WireError::InvalidField("data_grant.holder"));
        }
        if self.entries.len() > MAX_DATA_GRANT_ENTRIES {
            return Err(WireError::InvalidField("data_grant.entries"));
        }
        let mut prev: Option<(u64, u8)> = None;
        for &entry in &self.entries {
            entry.validate()?;
            let key = (entry.object_id, entry.kind);
            if let Some(p) = prev
                && key <= p
            {
                return Err(WireError::InvalidField(
                    "data_grant.entries must be strictly ascending by (object_id, kind)",
                ));
            }
            prev = Some(key);
        }
        Ok(())
    }

    /// Validate and encode the signed portion of this grant (everything before the 64-byte signature).
    pub fn encode_signed_bytes(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;

        let total_len = DATA_GRANT_FIXED_HEADER_LEN
            + 1
            + self.audience.len()
            + 1
            + self.namespace.len()
            + 1
            + self.holder.len()
            + 1
            + self.entries.len() * DATA_GRANT_ENTRY_WIRE_LEN;
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&DATA_GRANT_MAGIC);
        out.extend_from_slice(&DATA_GRANT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.kid.to_le_bytes());
        out.extend_from_slice(&self.job_id.to_le_bytes());
        out.extend_from_slice(&self.incarnation.to_le_bytes());
        out.extend_from_slice(&self.attempt.0.to_le_bytes());
        out.extend_from_slice(&self.epoch.0.to_le_bytes());
        out.extend_from_slice(&self.worker_id.to_le_bytes());
        out.extend_from_slice(&self.not_after_unix_ms.to_le_bytes());
        out.extend_from_slice(&self.ephemeral_kinds.to_le_bytes());
        out.push(self.audience.len() as u8);
        out.extend_from_slice(self.audience.as_bytes());
        out.push(self.namespace.len() as u8);
        out.extend_from_slice(self.namespace.as_bytes());
        out.push(self.holder.len() as u8);
        out.extend_from_slice(self.holder.as_bytes());
        out.push(self.entries.len() as u8);
        for entry in &self.entries {
            out.extend_from_slice(&entry.object_id.to_le_bytes());
            out.push(entry.kind);
            out.push(entry.ops);
        }
        Ok(out)
    }

    /// Decode a complete signed grant (`signed_bytes || signature`), returning the validated
    /// [`DataGrant`], the signed-bytes slice, and the trailing 64-byte signature.
    pub fn decode(
        bytes: &[u8],
    ) -> Result<(Self, &[u8], &[u8; DATA_GRANT_SIGNATURE_LEN]), WireError> {
        let (grant, signed_len) = decode_signed_prefix(bytes)?;
        let expected_total = signed_len + DATA_GRANT_SIGNATURE_LEN;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        if bytes.len() > expected_total {
            return Err(WireError::TrailingBytes(bytes.len() - expected_total));
        }
        let signed_bytes = &bytes[..signed_len];
        let signature: &[u8; DATA_GRANT_SIGNATURE_LEN] = bytes[signed_len..expected_total]
            .try_into()
            .expect("length checked");
        Ok((grant, signed_bytes, signature))
    }

    /// Decode and validate only the signed bytes of a grant (without a trailing signature).
    pub fn decode_signed_bytes(bytes: &[u8]) -> Result<Self, WireError> {
        let (grant, signed_len) = decode_signed_prefix(bytes)?;
        if bytes.len() > signed_len {
            return Err(WireError::TrailingBytes(bytes.len() - signed_len));
        }
        Ok(grant)
    }

    /// Returns `true` if this grant contains an entry for `(object_id, kind)` that has every
    /// bit in `op_bit` set.
    ///
    /// Always returns `false` when `kind` is unknown, `object_id` is zero, or `op_bit` is zero
    /// or contains unknown bits. Relies on `entries` being sorted by `(object_id, kind)`, as
    /// enforced by [`Self::validate`] and [`Self::decode`].
    pub fn allows(&self, kind: u8, object_id: u64, op_bit: u8) -> bool {
        if object_id == 0
            || !is_valid_data_object_kind(kind)
            || op_bit == 0
            || (op_bit & !DATA_GRANT_OPS_MASK) != 0
        {
            return false;
        }
        self.entries
            .binary_search_by_key(&(object_id, kind), |e| (e.object_id, e.kind))
            .ok()
            .is_some_and(|idx| (self.entries[idx].ops & op_bit) == op_bit)
    }

    /// Returns `true` if this grant permits creating ephemeral objects of wire `kind`.
    pub const fn allows_ephemeral(&self, kind: u8) -> bool {
        is_valid_data_object_kind(kind) && (self.ephemeral_kinds & (1u16 << kind)) != 0
    }
}

fn decode_signed_prefix(bytes: &[u8]) -> Result<(DataGrant, usize), WireError> {
    if bytes.len() < 4 {
        return Err(WireError::BufferTooShort {
            expected: 4,
            actual: bytes.len(),
        });
    }
    let magic: [u8; 4] = bytes[0..4].try_into().expect("length checked");
    if magic != DATA_GRANT_MAGIC {
        return Err(WireError::InvalidMagic(magic));
    }
    if bytes.len() < 6 {
        return Err(WireError::BufferTooShort {
            expected: 6,
            actual: bytes.len(),
        });
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != DATA_GRANT_VERSION {
        return Err(WireError::UnsupportedVersion(version));
    }
    if bytes.len() < DATA_GRANT_FIXED_HEADER_LEN {
        return Err(WireError::BufferTooShort {
            expected: DATA_GRANT_FIXED_HEADER_LEN,
            actual: bytes.len(),
        });
    }

    let kid = u32::from_le_bytes(bytes[6..10].try_into().expect("length checked"));
    let job_id = JobId::from_le_bytes(bytes[10..20].try_into().expect("length checked"));
    let incarnation = u64::from_le_bytes(bytes[20..28].try_into().expect("length checked"));
    let attempt = Attempt(u32::from_le_bytes(
        bytes[28..32].try_into().expect("length checked"),
    ));
    let epoch = PlacementEpoch(u64::from_le_bytes(
        bytes[32..40].try_into().expect("length checked"),
    ));
    let worker_id = u64::from_le_bytes(bytes[40..48].try_into().expect("length checked"));
    let not_after_unix_ms = u64::from_le_bytes(bytes[48..56].try_into().expect("length checked"));
    let ephemeral_kinds = u16::from_le_bytes([bytes[56], bytes[57]]);

    let mut off = DATA_GRANT_FIXED_HEADER_LEN;

    if bytes.len() < off + 1 {
        return Err(WireError::BufferTooShort {
            expected: off + 1,
            actual: bytes.len(),
        });
    }
    let audience_len = bytes[off] as usize;
    off += 1;
    if audience_len == 0 || audience_len > MAX_DATA_GRANT_AUDIENCE_LEN {
        return Err(WireError::InvalidField("data_grant.audience"));
    }
    if bytes.len() < off + audience_len {
        return Err(WireError::BufferTooShort {
            expected: off + audience_len,
            actual: bytes.len(),
        });
    }
    let audience = core::str::from_utf8(&bytes[off..off + audience_len])
        .map_err(|_| WireError::InvalidField("data_grant.audience"))?
        .to_owned();
    off += audience_len;

    if bytes.len() < off + 1 {
        return Err(WireError::BufferTooShort {
            expected: off + 1,
            actual: bytes.len(),
        });
    }
    let namespace_len = bytes[off] as usize;
    off += 1;
    if namespace_len == 0 || namespace_len > MAX_DATA_GRANT_NAMESPACE_LEN {
        return Err(WireError::InvalidField("data_grant.namespace"));
    }
    if bytes.len() < off + namespace_len {
        return Err(WireError::BufferTooShort {
            expected: off + namespace_len,
            actual: bytes.len(),
        });
    }
    let namespace = core::str::from_utf8(&bytes[off..off + namespace_len])
        .map_err(|_| WireError::InvalidField("data_grant.namespace"))?
        .to_owned();
    off += namespace_len;

    if bytes.len() < off + 1 {
        return Err(WireError::BufferTooShort {
            expected: off + 1,
            actual: bytes.len(),
        });
    }
    let holder_len = bytes[off] as usize;
    off += 1;
    if holder_len == 0 {
        return Err(WireError::InvalidField("data_grant.holder"));
    }
    if bytes.len() < off + holder_len {
        return Err(WireError::BufferTooShort {
            expected: off + holder_len,
            actual: bytes.len(),
        });
    }
    let holder = core::str::from_utf8(&bytes[off..off + holder_len])
        .map_err(|_| WireError::InvalidField("data_grant.holder"))?
        .to_owned();
    off += holder_len;

    if bytes.len() < off + 1 {
        return Err(WireError::BufferTooShort {
            expected: off + 1,
            actual: bytes.len(),
        });
    }
    let entry_count = bytes[off] as usize;
    off += 1;
    if entry_count > MAX_DATA_GRANT_ENTRIES {
        return Err(WireError::InvalidField("data_grant.entries"));
    }
    let entries_bytes = entry_count * DATA_GRANT_ENTRY_WIRE_LEN;
    if bytes.len() < off + entries_bytes {
        return Err(WireError::BufferTooShort {
            expected: off + entries_bytes,
            actual: bytes.len(),
        });
    }

    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let object_id = u64::from_le_bytes(bytes[off..off + 8].try_into().expect("length checked"));
        let kind = bytes[off + 8];
        let ops = bytes[off + 9];
        off += DATA_GRANT_ENTRY_WIRE_LEN;
        entries.push(DataGrantEntry {
            object_id,
            kind,
            ops,
        });
    }

    let grant = DataGrant {
        kid,
        job_id,
        incarnation,
        attempt,
        epoch,
        worker_id,
        not_after_unix_ms,
        ephemeral_kinds,
        audience,
        namespace,
        holder,
        entries,
    };
    grant.validate()?;
    Ok((grant, off))
}
