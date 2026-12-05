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

/// Project identifier.
pub type ProjectId = u64;

/// Monotonically increasing fencing token issued on each new lease/lock grant for a resource.
///
/// `FencingToken(0)` is the sentinel value indicating no grant has ever been issued; valid grants
/// start at `FencingToken(1)` and strictly increase per resource across expiry, revocation,
/// release, and leader changes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct FencingToken(pub u64);

impl FencingToken {
    /// Sentinel zero token (never granted to any holder).
    pub const ZERO: Self = Self(0);

    /// Raw numeric token value.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Return the next strictly greater token, or `None` on `u64::MAX` overflow.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

impl core::fmt::Display for FencingToken {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FencingToken({})", self.0)
    }
}

/// Worker identifier assigned on `join`.
pub type WorkerId = u64;

/// Fixed byte length of a text-encoded [`WorkerId`] (`"worker-"` + 13 Crockford base32 chars).
pub const WORKER_ID_TEXT_LEN: usize = 20;

/// Required prefix of a text-encoded [`WorkerId`] (`"worker-"`).
pub const WORKER_ID_TEXT_PREFIX: &str = "worker-";

/// Fixed-size stack-allocated canonical text form of a [`WorkerId`].
///
/// Always 20 ASCII bytes: `"worker-"` followed by 13 lowercase Crockford base32
/// characters encoding the 64-bit id in big-endian bit order. The 13 characters
/// hold 65 bits with the top bit fixed to zero, so the first character is always
/// `'0'..='f'`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct WorkerIdText {
    bytes: [u8; WORKER_ID_TEXT_LEN],
}

impl WorkerIdText {
    /// Return the formatted worker id as a string slice.
    pub const fn as_str(&self) -> &str {
        match core::str::from_utf8(&self.bytes) {
            Ok(s) => s,
            Err(_) => unreachable!(),
        }
    }
}

impl AsRef<str> for WorkerIdText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl core::fmt::Display for WorkerIdText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.pad(self.as_str())
    }
}

impl core::fmt::Debug for WorkerIdText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("WorkerIdText").field(&self.as_str()).finish()
    }
}

/// Format a [`WorkerId`] into its fixed 20-byte canonical text form without allocation.
pub const fn format_worker_id(id: WorkerId) -> WorkerIdText {
    WorkerIdText {
        bytes: encode_worker_id_bytes(id),
    }
}

/// Parse a canonical text-encoded [`WorkerId`] (`"worker-"` followed by 13
/// lowercase Crockford base32 characters).
///
/// Parsing is strict: lowercase only, exact length, no surrounding whitespace,
/// and no Crockford aliases (`i`, `l`, `o`). The first character must be
/// `'0'..='f'` so the 65-bit base32 payload fits in a `u64`; any higher alphabet
/// character fails with [`IdTextError::Overflow`].
pub const fn parse_worker_id(s: &str) -> Result<WorkerId, IdTextError> {
    let bytes = s.as_bytes();
    let prefix = WORKER_ID_TEXT_PREFIX.as_bytes();
    if !starts_with_bytes(bytes, prefix) {
        if starts_with_bytes(bytes, JobId::TEXT_PREFIX.as_bytes()) {
            return Err(IdTextError::WrongKind {
                expected: "worker",
                found: "job",
            });
        }
        return Err(IdTextError::MissingPrefix {
            expected: WORKER_ID_TEXT_PREFIX,
        });
    }
    if bytes.len() != WORKER_ID_TEXT_LEN {
        return Err(IdTextError::Length {
            expected: WORKER_ID_TEXT_LEN,
            found: bytes.len(),
        });
    }
    let first = CROCKFORD_DECODE[bytes[prefix.len()] as usize];
    if first == CROCKFORD_INVALID {
        return Err(IdTextError::Character {
            index: prefix.len(),
        });
    }
    if first > 0x0F {
        return Err(IdTextError::Overflow);
    }
    let mut value = first as u64;
    let mut j = 1usize;
    while j < WORKER_ID_BODY_LEN {
        let index = prefix.len() + j;
        let digit = CROCKFORD_DECODE[bytes[index] as usize];
        if digit == CROCKFORD_INVALID {
            return Err(IdTextError::Character { index });
        }
        value = (value << 5) | (digit as u64);
        j += 1;
    }
    Ok(value)
}

/// Errors returned when parsing a text-encoded [`JobId`] or [`WorkerId`].
///
/// Formatted messages never echo the rejected input so callers can surface them
/// in API responses or logs without reflecting arbitrary bytes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IdTextError {
    /// Input began with the prefix of another known id kind (for example
    /// `"worker-"` where a `"job-"` id was expected); formats as
    /// `"expected a job id (job-...), got a worker id"` (or its mirror).
    WrongKind {
        expected: &'static str,
        found: &'static str,
    },
    /// Input did not start with the required prefix (`"job-"` or `"worker-"`).
    MissingPrefix { expected: &'static str },
    /// Input had the expected prefix, but its total byte length differed from `expected`.
    Length { expected: usize, found: usize },
    /// Input contained a byte outside the lowercase Crockford base32 alphabet
    /// at zero-based byte offset `index` in the input string.
    Character { index: usize },
    /// Worker id's 13-character base32 body exceeded 64 bits (first character above `'f'`).
    Overflow,
}

impl core::fmt::Display for IdTextError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongKind { expected, found } => {
                write!(
                    f,
                    "expected a {expected} id ({expected}-...), got a {found} id"
                )
            }
            Self::MissingPrefix { expected } => {
                write!(f, "missing id prefix \"{expected}\"")
            }
            Self::Length { expected, found } => {
                write!(
                    f,
                    "invalid id length: expected {expected} bytes, got {found}"
                )
            }
            Self::Character { index } => {
                write!(f, "invalid id character at byte {index}")
            }
            Self::Overflow => f.write_str("worker id overflows 64 bits"),
        }
    }
}

impl std::error::Error for IdTextError {}

/// Interned shape class identifier (arch, platform class, GPU/CPU feature profile).
pub type ShapeClassId = u32;

/// Network/egress/security policy identifier.
pub type PolicyId = u32;

/// Log shard identifier (16 bits of [`JobId`]).
///
/// Partitioned into a 6-bit region ID (bits `10..=15`, `0..=63`) and a 10-bit
/// region-local shard ID (bits `0..=9`, `0..=1023`) while keeping [`JobId`] at
/// exactly 80 bits (10 bytes). Existing single-region shards (`0..=1023`) have
/// `region_id == 0`.
pub type ShardId = u16;

/// Number of high bits in [`ShardId`] allocated to the region identifier.
pub const JOB_ID_REGION_BITS: u32 = 6;

/// Maximum valid region identifier encoded in [`ShardId`] (`(1 << 6) - 1`).
pub const MAX_JOB_REGION_ID: u8 = 63;

/// Number of low bits in [`ShardId`] allocated to the region-local shard identifier.
pub const JOB_ID_LOCAL_SHARD_BITS: u32 = 10;

/// Maximum valid region-local shard identifier encoded in [`ShardId`] (`(1 << 10) - 1`).
pub const MAX_JOB_LOCAL_SHARD: u16 = 1023;

/// Bitmask covering the 10-bit region-local shard identifier within [`ShardId`].
pub const JOB_ID_LOCAL_SHARD_MASK: u16 = 0x03FF;

/// Pack a `(region_id, local_shard)` pair into a 16-bit [`ShardId`].
///
/// Returns [`WireError::InvalidField`] if `region_id > MAX_JOB_REGION_ID` or
/// `local_shard > MAX_JOB_LOCAL_SHARD`.
pub const fn pack_shard_id(region_id: u8, local_shard: u16) -> Result<ShardId, WireError> {
    if region_id > MAX_JOB_REGION_ID {
        return Err(WireError::InvalidField("shard_id.region_id"));
    }
    if local_shard > MAX_JOB_LOCAL_SHARD {
        return Err(WireError::InvalidField("shard_id.local_shard"));
    }
    Ok(((region_id as u16) << JOB_ID_LOCAL_SHARD_BITS) | local_shard)
}

/// Extract the 6-bit region identifier (`0..=63`) from a [`ShardId`].
pub const fn shard_region_id(shard: ShardId) -> u8 {
    (shard >> JOB_ID_LOCAL_SHARD_BITS) as u8
}

/// Extract the 10-bit region-local shard identifier (`0..=1023`) from a [`ShardId`].
pub const fn shard_local_id(shard: ShardId) -> u16 {
    shard & JOB_ID_LOCAL_SHARD_MASK
}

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
///
/// Text form (`Display` / `FromStr`): `job-` followed by 16 lowercase Crockford base32 characters
/// encoding `shard` then `sequence` in big-endian byte order (e.g. `(0, 400)` is
/// `job-00000000000000cg`), so text order matches `(shard, sequence)` order; the binary wire
/// encoding ([`Self::to_le_bytes`]) is little-endian, not big-endian.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct JobId {
    pub shard: ShardId,
    pub sequence: u64,
}

impl JobId {
    /// Fixed wire size in bytes (`u16` shard + `u64` sequence = 10 bytes = 80 bits).
    pub const WIRE_LEN: usize = 10;

    /// Fixed byte length of the canonical text form (`"job-"` + 16 Crockford base32 chars).
    pub const TEXT_LEN: usize = 20;

    /// Required prefix of the canonical text form (`"job-"`).
    pub const TEXT_PREFIX: &str = "job-";

    /// Zero sentinel (used in create requests before the shard assigns an ID).
    pub const ZERO: Self = Self {
        shard: 0,
        sequence: 0,
    };

    /// Construct a new [`JobId`].
    pub const fn new(shard: ShardId, sequence: u64) -> Self {
        Self { shard, sequence }
    }

    /// Construct a [`JobId`] from a `(region_id, local_shard)` pair and `sequence`.
    ///
    /// Returns [`WireError::InvalidField`] if `region_id > MAX_JOB_REGION_ID` or
    /// `local_shard > MAX_JOB_LOCAL_SHARD`.
    pub const fn with_region(
        region_id: u8,
        local_shard: u16,
        sequence: u64,
    ) -> Result<Self, WireError> {
        match pack_shard_id(region_id, local_shard) {
            Ok(shard) => Ok(Self { shard, sequence }),
            Err(e) => Err(e),
        }
    }

    /// Extract the 6-bit region identifier (`0..=63`) from this job's shard.
    pub const fn region_id(self) -> u8 {
        shard_region_id(self.shard)
    }

    /// Extract the 10-bit region-local shard identifier (`0..=1023`) from this job's shard.
    pub const fn local_shard(self) -> u16 {
        shard_local_id(self.shard)
    }

    /// Returns `true` if this is the zero sentinel.
    pub const fn is_zero(self) -> bool {
        self.shard == 0 && self.sequence == 0
    }

    /// Number of low bits of [`Self::private_network_id`] that hold `sequence`.
    pub const PRIVATE_NETWORK_SEQUENCE_BITS: u32 = 47;

    /// The id of this job's private home network: `shard << 47 | sequence`.
    ///
    /// No two jobs share one, it is never zero (which a record uses for "not set"), and bit
    /// 63 is clear, so it is never a mesh id ([`crate::MESH_ID_BIT`]). `None` for the zero
    /// sentinel and when `sequence` does not fit in 47 bits.
    ///
    /// Every component that names a job's home network must use this value, or two of them
    /// disagree about who is on it. A caller that gets `None` must refuse the job and must
    /// never truncate the sequence. This is a tighter limit than the 80 bits of a job id that
    /// a private IPv6 address keeps: a job whose sequence is 2^47 or more has no home network,
    /// so whoever assigns sequences has to stop short of it.
    pub const fn private_network_id(self) -> Option<u64> {
        if self.is_zero() || self.sequence >> Self::PRIVATE_NETWORK_SEQUENCE_BITS != 0 {
            return None;
        }
        Some(((self.shard as u64) << Self::PRIVATE_NETWORK_SEQUENCE_BITS) | self.sequence)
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

impl core::fmt::Display for JobId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let bytes = encode_job_id_bytes(*self);
        let text = match core::str::from_utf8(&bytes) {
            Ok(s) => s,
            Err(_) => unreachable!(),
        };
        f.pad(text)
    }
}

impl core::str::FromStr for JobId {
    type Err = IdTextError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_job_id(s)
    }
}

const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const CROCKFORD_INVALID: u8 = 0xFF;

const CROCKFORD_DECODE: [u8; 256] = {
    let mut table = [CROCKFORD_INVALID; 256];
    let mut i = 0usize;
    while i < 32 {
        table[CROCKFORD_ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    table
};

const JOB_ID_BODY_LEN: usize = 16;
const WORKER_ID_BODY_LEN: usize = 13;

const _: () = assert!(JobId::TEXT_PREFIX.len() + JOB_ID_BODY_LEN == JobId::TEXT_LEN);
const _: () = assert!(WORKER_ID_TEXT_PREFIX.len() + WORKER_ID_BODY_LEN == WORKER_ID_TEXT_LEN);

const fn starts_with_bytes(haystack: &[u8], prefix: &[u8]) -> bool {
    if haystack.len() < prefix.len() {
        return false;
    }
    let mut i = 0usize;
    while i < prefix.len() {
        if haystack[i] != prefix[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn encode_job_id_bytes(id: JobId) -> [u8; JobId::TEXT_LEN] {
    let mut out = [0u8; JobId::TEXT_LEN];
    let prefix = JobId::TEXT_PREFIX.as_bytes();
    let mut i = 0usize;
    while i < prefix.len() {
        out[i] = prefix[i];
        i += 1;
    }
    // Big-endian bit order: shard (high 16 bits) then sequence (low 64 bits).
    // Matches the IPv6 host-bit layout in `rvisor-kernel-net`, not `JobId::to_le_bytes`.
    let bits = ((id.shard as u128) << 64) | (id.sequence as u128);
    let mut j = 0usize;
    while j < JOB_ID_BODY_LEN {
        let shift = 75 - 5 * j;
        out[prefix.len() + j] = CROCKFORD_ALPHABET[((bits >> shift) & 0x1F) as usize];
        j += 1;
    }
    out
}

const fn parse_job_id(s: &str) -> Result<JobId, IdTextError> {
    let bytes = s.as_bytes();
    let prefix = JobId::TEXT_PREFIX.as_bytes();
    if !starts_with_bytes(bytes, prefix) {
        if starts_with_bytes(bytes, WORKER_ID_TEXT_PREFIX.as_bytes()) {
            return Err(IdTextError::WrongKind {
                expected: "job",
                found: "worker",
            });
        }
        return Err(IdTextError::MissingPrefix {
            expected: JobId::TEXT_PREFIX,
        });
    }
    if bytes.len() != JobId::TEXT_LEN {
        return Err(IdTextError::Length {
            expected: JobId::TEXT_LEN,
            found: bytes.len(),
        });
    }
    let mut bits = 0u128;
    let mut j = 0usize;
    while j < JOB_ID_BODY_LEN {
        let index = prefix.len() + j;
        let digit = CROCKFORD_DECODE[bytes[index] as usize];
        if digit == CROCKFORD_INVALID {
            return Err(IdTextError::Character { index });
        }
        bits = (bits << 5) | (digit as u128);
        j += 1;
    }
    Ok(JobId {
        shard: (bits >> 64) as u16,
        sequence: bits as u64,
    })
}

const fn encode_worker_id_bytes(id: WorkerId) -> [u8; WORKER_ID_TEXT_LEN] {
    let mut out = [0u8; WORKER_ID_TEXT_LEN];
    let prefix = WORKER_ID_TEXT_PREFIX.as_bytes();
    let mut i = 0usize;
    while i < prefix.len() {
        out[i] = prefix[i];
        i += 1;
    }
    // 13 base32 characters hold 65 bits; bit 64 is always 0, so the first char is '0'..='f'.
    let mut j = 0usize;
    while j < WORKER_ID_BODY_LEN {
        let shift = 60 - 5 * j;
        out[prefix.len() + j] = CROCKFORD_ALPHABET[((id >> shift) & 0x1F) as usize];
        j += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crockford_alphabet_is_32_sorted_lowercase_ascii_and_bijective() {
        assert_eq!(CROCKFORD_ALPHABET.len(), 32);
        for window in CROCKFORD_ALPHABET.windows(2) {
            assert!(
                window[0] < window[1],
                "alphabet must be strictly ASCII-sorted for lexicographic ordering"
            );
        }
        for excluded in *b"ilouILOU" {
            assert_eq!(CROCKFORD_DECODE[excluded as usize], CROCKFORD_INVALID);
        }
        let mut valid_count = 0usize;
        for byte in 0u8..=u8::MAX {
            let decoded = CROCKFORD_DECODE[byte as usize];
            if decoded != CROCKFORD_INVALID {
                assert_eq!(CROCKFORD_ALPHABET[decoded as usize], byte);
                assert!(byte.is_ascii_digit() || byte.is_ascii_lowercase());
                valid_count += 1;
            }
        }
        assert_eq!(valid_count, 32);
    }

    #[test]
    fn private_network_id_is_shard_then_47_bits_of_sequence_and_never_a_mesh_id() {
        const MAX_SEQUENCE: u64 = (1 << 47) - 1;
        let vectors = [
            (JobId::ZERO, None),
            (JobId::new(0, 400), Some(400)),
            (JobId::new(1, 0), Some(0x0000_8000_0000_0000)),
            (JobId::new(0x0401, 7), Some(0x0200_8000_0000_0007)),
            (JobId::new(0, MAX_SEQUENCE), Some(0x0000_7fff_ffff_ffff)),
            (
                JobId::new(u16::MAX, MAX_SEQUENCE),
                Some(0x7fff_ffff_ffff_ffff),
            ),
            (JobId::new(0, MAX_SEQUENCE + 1), None),
            (JobId::new(u16::MAX, u64::MAX), None),
        ];
        for (job_id, expected) in vectors {
            assert_eq!(job_id.private_network_id(), expected, "{job_id:?}");
            if let Some(network_id) = expected {
                assert_eq!(network_id & crate::MESH_ID_BIT, 0, "{job_id:?}");
            }
        }
        const AT_COMPILE_TIME: Option<u64> = JobId::new(2, 3).private_network_id();
        assert_eq!(AT_COMPILE_TIME, Some(0x0001_0000_0000_0003));
    }

    #[test]
    fn const_codec_helpers_evaluate_at_compile_time() {
        const SAMPLE_JOB: [u8; JobId::TEXT_LEN] = encode_job_id_bytes(JobId::new(0, 400));
        const SAMPLE_WORKER: WorkerIdText = format_worker_id(400);
        const PARSED_WORKER: Result<WorkerId, IdTextError> =
            parse_worker_id("worker-00000000000cg");

        assert_eq!(&SAMPLE_JOB, b"job-00000000000000cg");
        assert_eq!(SAMPLE_WORKER.as_str(), "worker-00000000000cg");
        assert_eq!(PARSED_WORKER, Ok(400));
    }
}
