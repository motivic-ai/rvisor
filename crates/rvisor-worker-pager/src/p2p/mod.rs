//! Intra-AZ peer-to-peer chunk seeding, ephemeral AZ peer tracking, gossip Bloom-filter
//! membership, SVID mTLS 1.3 chunk serving, and hedged S3 fallback (`rvisor-worker-pager`).

pub mod fetcher;
pub mod gossip;
pub mod proto;
pub mod seeder;
pub mod tracker;
pub(crate) mod transport;

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobError, BlobId};
use rvisor_common::bin::BinError;

pub use fetcher::{
    DEFAULT_ANNOUNCE_TTL, DEFAULT_HEDGE_TIMEOUT, DEFAULT_MAX_PEER_ATTEMPTS, DEFAULT_PEER_TIMEOUT,
    DEFAULT_QUARANTINE_DURATION, DirectS3Directory, MAX_HEDGE_TIMEOUT, P2pSeedingConfig,
    P2pSeedingStore, PeerDirectory,
};
pub use gossip::{
    ChunkBloomFilter, DEFAULT_BLOOM_BITS_PER_CHUNK, DEFAULT_BLOOM_NUM_HASHES, GossipBloomDirectory,
    GossipBloomMesh, GossipRoundStats,
};
pub use proto::{
    ChunkRequest, ChunkResponse, MAX_ANNOUNCE_CHUNKS, MAX_ID_BYTES, MAX_LOOKUP_CHUNKS,
    MAX_P2P_FRAME_BYTES, MAX_PEERS_PER_CHUNK, P2P_PROTO_MAGIC, P2P_PROTO_VERSION, TrackerRequest,
    TrackerResponse, decode_chunk_request, decode_chunk_response, decode_tracker_request,
    decode_tracker_response, encode_chunk_request, encode_chunk_response, encode_tracker_request,
    encode_tracker_response,
};
pub use seeder::{
    ChunkSeederClient, ChunkSeederConfig, ChunkSeederServer, ChunkSource, MemoryChunkSource,
    PagerCacheChunkSource, verify_blob_bytes, verify_chunk_sha256,
};
pub use tracker::{
    AzChunkTracker, AzTrackerClient, AzTrackerServer, AzTrackerServerConfig, TrackerStats,
};

/// Identifier for an addressable chunk within a content-addressed blob.
///
/// For whole-blob seeding (`GetBlob`), `unit_idx` is `0` (see [`ChunkKey::whole_blob`]).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ChunkKey {
    pub blob_id: BlobId,
    pub unit_idx: u32,
}

impl ChunkKey {
    /// Construct a [`ChunkKey`] for a specific fetch unit of `blob_id`.
    pub const fn new(blob_id: BlobId, unit_idx: u32) -> Self {
        Self { blob_id, unit_idx }
    }

    /// Construct a [`ChunkKey`] representing a whole content-addressed blob (`unit_idx = 0`).
    pub const fn whole_blob(blob_id: BlobId) -> Self {
        Self {
            blob_id,
            unit_idx: 0,
        }
    }
}

/// Network identity and address of a worker peer participating in intra-AZ P2P seeding.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct PeerEndpoint {
    /// Stable worker identifier (for example instance ID or SPIFFE node ID).
    pub peer_id: String,
    /// `host:port` TCP address of the peer's [`ChunkSeederServer`].
    pub addr: String,
}

impl PeerEndpoint {
    /// Construct a new [`PeerEndpoint`].
    pub fn new(peer_id: impl Into<String>, addr: impl Into<String>) -> Self {
        Self {
            peer_id: peer_id.into(),
            addr: addr.into(),
        }
    }
}

/// Candidate seeder plan for a single requested [`ChunkKey`], returned in rarest-first order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkPeerPlan {
    pub chunk: ChunkKey,
    /// Total number of active seeders in the AZ holding `chunk` (before `max_peers` truncation).
    pub seeder_count: u32,
    /// Candidate peers ordered with per-AZ striping to spread load across seeders.
    pub peers: Vec<PeerEndpoint>,
}

/// Errors returned by P2P chunk seeding, AZ peer tracking, and gossip discovery.
#[derive(Debug)]
pub enum P2pError {
    /// Underlying socket or filesystem I/O error.
    Io(io::Error),
    /// Backing blob store error.
    Blob(BlobError),
    /// Wire framing or protocol violation.
    Protocol(String),
    /// Unsupported `"RVPS"` wire protocol version.
    UnsupportedVersion { found: u16, expected: u16 },
    /// Invalid configuration parameter.
    InvalidConfig(String),
    /// Peer mTLS authentication or SPIFFE RBAC failure.
    Unauthorized(String),
    /// Requested blob or chunk was not present on the peer.
    NotFound(ChunkKey),
    /// Whole-blob SHA-256 verification failed against its content-addressed [`BlobId`].
    DigestMismatch { expected: BlobId, actual: BlobId },
    /// Sub-blob chunk SHA-256 verification failed against its expected leaf/chunk digest.
    ChunkDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// Operation timed out waiting on peer or tracker I/O.
    Timeout(String),
    /// Structured error returned by a remote seeder or tracker.
    Remote(String),
}

impl P2pError {
    /// Convert this [`P2pError`] into a [`BlobError`] for [`rvisor_blob::BlobStore`] callers.
    pub fn into_blob_error(self) -> BlobError {
        match self {
            Self::Blob(err) => err,
            Self::Io(err) => BlobError::Io(err),
            Self::NotFound(key) => BlobError::NotFound(key.blob_id),
            Self::DigestMismatch { expected, actual } => {
                BlobError::BlobIdMismatch { expected, actual }
            }
            Self::ChunkDigestMismatch { expected, actual } => {
                BlobError::DigestMismatch { expected, actual }
            }
            Self::InvalidConfig(msg) => BlobError::InvalidConfig(msg),
            Self::Unauthorized(msg) => BlobError::Unauthorized(msg),
            Self::Protocol(msg) => BlobError::InvalidFormat(msg),
            Self::UnsupportedVersion { found, .. } => BlobError::UnsupportedVersion {
                kind: "RVPS",
                version: found,
            },
            Self::Timeout(msg) => BlobError::Io(io::Error::new(io::ErrorKind::TimedOut, msg)),
            Self::Remote(msg) => BlobError::Io(io::Error::other(msg)),
        }
    }
}

impl fmt::Display for P2pError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "p2p I/O error: {err}"),
            Self::Blob(err) => write!(f, "p2p blob error: {err}"),
            Self::Protocol(msg) => write!(f, "p2p protocol error: {msg}"),
            Self::UnsupportedVersion { found, expected } => {
                write!(
                    f,
                    "unsupported RVPS wire version {found} (expected {expected})"
                )
            }
            Self::InvalidConfig(msg) => write!(f, "invalid p2p config: {msg}"),
            Self::Unauthorized(msg) => write!(f, "p2p unauthorized: {msg}"),
            Self::NotFound(key) => {
                write!(
                    f,
                    "chunk not found (blob={:?}, unit={})",
                    key.blob_id, key.unit_idx
                )
            }
            Self::DigestMismatch { expected, actual } => {
                write!(
                    f,
                    "p2p blob SHA-256 mismatch: expected {expected:?}, got {actual:?}"
                )
            }
            Self::ChunkDigestMismatch { expected, actual } => {
                write!(
                    f,
                    "p2p chunk SHA-256 mismatch: expected {expected:02x?}, got {actual:02x?}"
                )
            }
            Self::Timeout(msg) => write!(f, "p2p timeout: {msg}"),
            Self::Remote(msg) => write!(f, "p2p remote error: {msg}"),
        }
    }
}

impl std::error::Error for P2pError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Blob(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for P2pError {
    fn from(err: io::Error) -> Self {
        if matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            Self::Timeout(err.to_string())
        } else {
            Self::Io(err)
        }
    }
}

impl From<BlobError> for P2pError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<BinError> for P2pError {
    fn from(err: BinError) -> Self {
        Self::Protocol(err.to_string())
    }
}

/// Point-in-time snapshot of [`P2pMetrics`] counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct P2pMetricsSnapshot {
    pub peer_hits: u64,
    pub s3_hits: u64,
    pub s3_hedges_triggered: u64,
    pub s3_hedge_wins: u64,
    pub peer_sha256_mismatches: u64,
    pub peer_timeouts: u64,
    pub peer_errors: u64,
    pub peer_bytes: u64,
    pub s3_bytes: u64,
    pub tracker_rpcs: u64,
    pub gossip_bytes: u64,
    pub gossip_false_positives: u64,
}

/// Lock-free atomic metrics for P2P chunk seeding and hedged S3 fallback.
#[derive(Debug, Default)]
pub struct P2pMetrics {
    pub peer_hits: AtomicU64,
    pub s3_hits: AtomicU64,
    pub s3_hedges_triggered: AtomicU64,
    pub s3_hedge_wins: AtomicU64,
    pub peer_sha256_mismatches: AtomicU64,
    pub peer_timeouts: AtomicU64,
    pub peer_errors: AtomicU64,
    pub peer_bytes: AtomicU64,
    pub s3_bytes: AtomicU64,
    pub tracker_rpcs: AtomicU64,
    pub gossip_bytes: AtomicU64,
    pub gossip_false_positives: AtomicU64,
}

impl P2pMetrics {
    /// Create a zeroed [`P2pMetrics`] instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a point-in-time [`P2pMetricsSnapshot`].
    pub fn snapshot(&self) -> P2pMetricsSnapshot {
        P2pMetricsSnapshot {
            peer_hits: self.peer_hits.load(Ordering::Relaxed),
            s3_hits: self.s3_hits.load(Ordering::Relaxed),
            s3_hedges_triggered: self.s3_hedges_triggered.load(Ordering::Relaxed),
            s3_hedge_wins: self.s3_hedge_wins.load(Ordering::Relaxed),
            peer_sha256_mismatches: self.peer_sha256_mismatches.load(Ordering::Relaxed),
            peer_timeouts: self.peer_timeouts.load(Ordering::Relaxed),
            peer_errors: self.peer_errors.load(Ordering::Relaxed),
            peer_bytes: self.peer_bytes.load(Ordering::Relaxed),
            s3_bytes: self.s3_bytes.load(Ordering::Relaxed),
            tracker_rpcs: self.tracker_rpcs.load(Ordering::Relaxed),
            gossip_bytes: self.gossip_bytes.load(Ordering::Relaxed),
            gossip_false_positives: self.gossip_false_positives.load(Ordering::Relaxed),
        }
    }
}
