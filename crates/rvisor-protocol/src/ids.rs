//! Core identifiers, blob tags, and distinct fencing counters.
//!
//! Three counters are kept distinct by type so callers cannot confuse them:
//! - [`LeaderTerm`]: log shard consensus leader term.
//! - [`LeaseTerm`]: worker membership lease term.
//! - [`PlacementEpoch`]: per-job placement epoch.

use sha2::{Digest as _, Sha256};

use crate::WireError;

/// 32-byte content digest.
pub type Digest = [u8; 32];

/// 16-byte client idempotency key for a create or resume request.
pub type RequestId = [u8; 16];

/// Domain tag hashed in front of every cron firing id.
pub const CRON_FIRING_ID_DOMAIN: &[u8] = b"rvisor.cron-firing.v1";

/// Request id of one firing of a cron schedule: the first 16 bytes of
/// `SHA-256(CRON_FIRING_ID_DOMAIN || schedule_id LE || scheduled_unix_sec LE)`, where
/// `scheduled_unix_sec` is the slot's wall-clock second, not the dispatch time. A dispatcher that
/// fires a slot more than once produces one id, so the log's request-id dedup starts one run per
/// slot; the tag keeps it apart from client request ids and other derivations.
pub fn deterministic_cron_firing_id(schedule_id: u64, scheduled_unix_sec: u64) -> RequestId {
    let digest = Sha256::new()
        .chain_update(CRON_FIRING_ID_DOMAIN)
        .chain_update(schedule_id.to_le_bytes())
        .chain_update(scheduled_unix_sec.to_le_bytes())
        .finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Tenant identifier.
pub type TenantId = u64;

/// Worker identifier assigned on `join`.
pub type WorkerId = u64;

/// Interned shape class identifier (arch, platform class, GPU/CPU feature profile).
pub type ShapeClassId = u32;

/// Network/egress/security policy identifier.
pub type PolicyId = u32;

/// Log shard identifier (16 bits of [`JobId`]).
pub type ShardId = u16;

/// Log shard leader term (fences stale leaders).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct LeaderTerm(pub u64);

/// Worker lease term (fences stale pushes after a worker lease expires or restarts).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct LeaseTerm(pub u64);

/// Per-job placement epoch (advances on every move or re-placement).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct PlacementEpoch(pub u64);

/// Placement attempt counter for a given request.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct Attempt(pub u32);

/// Blob class encoded in [`BlobTag`].
///
/// Blobs that hold references to other blobs are explicitly demarcated as
/// [`BlobClass::Index`] so garbage collection and replication can traverse
/// envelopes without parsing payloads.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum BlobClass {
    /// Opaque data blob holding no references.
    Data = 0,
    /// Index blob whose fixed envelope lists all referenced [`BlobId`]s.
    Index = 1,
}

impl BlobClass {
    /// Short key prefix for object storage and local blob directories.
    pub const fn key_prefix(self) -> &'static str {
        match self {
            Self::Data => "d",
            Self::Index => "i",
        }
    }
}

/// Content hash algorithm encoded in [`BlobTag`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum HashAlgorithm {
    /// SHA-256 over leaf digests (supports range verification).
    Sha256Leaf = 1,
}

/// Packed one-byte tag carrying [`HashAlgorithm`] (low 4 bits) and [`BlobClass`] (bit 7).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct BlobTag(pub u8);

impl BlobTag {
    const CLASS_BIT: u8 = 0x80;
    const ALG_MASK: u8 = 0x0F;

    /// Construct a tag from a hash algorithm and blob class.
    pub const fn new(alg: HashAlgorithm, class: BlobClass) -> Self {
        let class_bits = match class {
            BlobClass::Data => 0,
            BlobClass::Index => Self::CLASS_BIT,
        };
        Self(class_bits | (alg as u8))
    }

    /// Return the blob class (`Data` or `Index`).
    pub const fn class(self) -> BlobClass {
        if self.0 & Self::CLASS_BIT != 0 {
            BlobClass::Index
        } else {
            BlobClass::Data
        }
    }

    /// Return `true` if this tag denotes an index blob.
    pub const fn is_index(self) -> bool {
        matches!(self.class(), BlobClass::Index)
    }

    /// Decode the hash algorithm.
    pub const fn algorithm(self) -> Result<HashAlgorithm, WireError> {
        if self.0 & 0x70 != 0 {
            return Err(WireError::NonZeroReserved("blob_tag"));
        }
        match self.0 & Self::ALG_MASK {
            1 => Ok(HashAlgorithm::Sha256Leaf),
            v => Err(WireError::InvalidDiscriminant {
                field: "blob_tag.algorithm",
                value: v as u64,
            }),
        }
    }
}

/// Content-addressed blob identifier (`1 + 32 = 33` wire bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct BlobId {
    pub tag: BlobTag,
    pub digest: Digest,
}

impl BlobId {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = 33;

    /// Zero sentinel representing an absent optional blob reference.
    pub const ZERO: Self = Self {
        tag: BlobTag(0),
        digest: [0u8; 32],
    };

    /// Construct a new [`BlobId`].
    pub const fn new(tag: BlobTag, digest: Digest) -> Self {
        Self { tag, digest }
    }

    /// Returns `true` if both tag and digest are zero.
    pub fn is_zero(&self) -> bool {
        self.tag.0 == 0 && self.digest == [0u8; 32]
    }

    /// Encode to fixed 33-byte wire representation.
    pub fn to_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0] = self.tag.0;
        out[1..33].copy_from_slice(&self.digest);
        out
    }

    /// Decode from fixed 33-byte wire representation.
    pub fn from_bytes(bytes: [u8; Self::WIRE_LEN]) -> Self {
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&bytes[1..33]);
        Self {
            tag: BlobTag(bytes[0]),
            digest,
        }
    }
}

/// 80-bit globally unique job identifier: `(shard, sequence)`.
///
/// A job is the unit the control plane creates, places and terminates; a sandbox is one kind of job
/// (see `JobKind`).
///
/// Assigned by the shard log state machine's own counter on create commit
/// (never by the API front and never from the consensus batch index). Kept
/// across resume, move, and warden upgrade. Fits in the host bits of a
/// private IPv6 address.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct JobId {
    pub shard: ShardId,
    pub sequence: u64,
}

impl JobId {
    /// Fixed wire size in bytes (`u16` shard + `u64` sequence = 10 bytes = 80 bits).
    pub const WIRE_LEN: usize = 10;

    /// Zero sentinel (used in create requests before the shard assigns an ID).
    pub const ZERO: Self = Self {
        shard: 0,
        sequence: 0,
    };

    /// Construct a new [`JobId`].
    pub const fn new(shard: ShardId, sequence: u64) -> Self {
        Self { shard, sequence }
    }

    /// Returns `true` if this is the zero sentinel.
    pub const fn is_zero(self) -> bool {
        self.shard == 0 && self.sequence == 0
    }

    /// Encode as 10 little-endian bytes (`[shard: u16, sequence: u64]`).
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_LEN] {
        let s = self.shard.to_le_bytes();
        let seq = self.sequence.to_le_bytes();
        [
            s[0], s[1], seq[0], seq[1], seq[2], seq[3], seq[4], seq[5], seq[6], seq[7],
        ]
    }

    /// Decode from 10 little-endian bytes.
    pub const fn from_le_bytes(b: [u8; Self::WIRE_LEN]) -> Self {
        let shard = u16::from_le_bytes([b[0], b[1]]);
        let sequence = u64::from_le_bytes([b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9]]);
        Self { shard, sequence }
    }
}
