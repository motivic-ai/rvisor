//! Portable snapshot/resume/clone/move descriptor for mounted cloud buckets.
//!
//! [`BucketMountSnapshot`] carries ONLY mount identity and configuration
//! (`mount_path`, `grant_id`, `prefix`, `read_only`, `metadata_ttl_ms`) — never
//! credentials, tokens, or host file descriptors. On restore, the sandbox
//! re-mounts against the destination worker's pager grant cleanly.

use core::fmt;

use rvisor_common::bin::{BinError, BinReader, BinWriter};

/// Magic header for serialized [`BucketMountSnapshot`] descriptors (`"RVBM"`).
pub const BUCKET_MOUNT_SNAPSHOT_MAGIC: [u8; 4] = *b"RVBM";

/// Current [`BucketMountSnapshot`] binary schema version.
pub const BUCKET_MOUNT_SNAPSHOT_VERSION: u16 = 1;

/// Maximum permitted length in bytes for `mount_path` or `prefix`.
const MAX_SNAPSHOT_STR_LEN: usize = 4096;

/// Error returned when encoding or decoding a [`BucketMountSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BucketSnapshotError {
    InvalidMagic([u8; 4]),
    UnsupportedVersion(u16),
    Bin(BinError),
}

impl From<BinError> for BucketSnapshotError {
    fn from(err: BinError) -> Self {
        Self::Bin(err)
    }
}

impl fmt::Display for BucketSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic(m) => write!(f, "invalid bucket mount snapshot magic: {m:?}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported bucket mount snapshot version: {v}")
            }
            Self::Bin(e) => write!(f, "bucket mount snapshot binary error: {e}"),
        }
    }
}

impl std::error::Error for BucketSnapshotError {}

/// Portable, credential-free descriptor of a mounted [`super::BucketFs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BucketMountSnapshot {
    pub mount_path: String,
    pub grant_id: u32,
    pub prefix: String,
    pub read_only: bool,
    pub metadata_ttl_ms: u64,
}

impl BucketMountSnapshot {
    /// Encode this descriptor into its canonical little-endian binary format.
    pub fn encode(&self) -> Result<Vec<u8>, BucketSnapshotError> {
        let mut w = BinWriter::with_capacity(
            4 + 2 + 4 + 1 + 8 + 4 + self.mount_path.len() + self.prefix.len(),
        );
        w.put_bytes(&BUCKET_MOUNT_SNAPSHOT_MAGIC);
        w.put_u16(BUCKET_MOUNT_SNAPSHOT_VERSION);
        w.put_str_u16(&self.mount_path)?;
        w.put_u32(self.grant_id);
        w.put_str_u16(&self.prefix)?;
        w.put_bool(self.read_only);
        w.put_u64(self.metadata_ttl_ms);
        Ok(w.into_vec())
    }

    /// Decode a [`BucketMountSnapshot`] from its canonical binary representation.
    pub fn decode(bytes: &[u8]) -> Result<Self, BucketSnapshotError> {
        let mut r = BinReader::new(bytes);
        let magic = r.get_exact::<4>()?;
        if magic != BUCKET_MOUNT_SNAPSHOT_MAGIC {
            return Err(BucketSnapshotError::InvalidMagic(magic));
        }
        let version = r.get_u16()?;
        if version != BUCKET_MOUNT_SNAPSHOT_VERSION {
            return Err(BucketSnapshotError::UnsupportedVersion(version));
        }
        let mount_path = r.get_str_u16(MAX_SNAPSHOT_STR_LEN)?.to_owned();
        let grant_id = r.get_u32()?;
        let prefix = r.get_str_u16(MAX_SNAPSHOT_STR_LEN)?.to_owned();
        let read_only = r.get_bool()?;
        let metadata_ttl_ms = r.get_u64()?;
        r.finish_exact()?;
        Ok(Self {
            mount_path,
            grant_id,
            prefix,
            read_only,
            metadata_ttl_ms,
        })
    }
}
