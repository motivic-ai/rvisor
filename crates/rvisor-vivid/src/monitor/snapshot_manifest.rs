//! Versioned binary manifest for Vivid VM snapshots (`RVVM0001`).

use core::fmt;

use rvisor_protocol::BlobId;

/// Binary magic header for [`VividSnapshotManifest`].
pub(crate) const MANIFEST_MAGIC: &[u8; 8] = b"RVVM0001";

/// Current and only supported [`VividSnapshotManifest`] format version.
pub(crate) const MANIFEST_VERSION: u32 = 1;

/// Fixed byte length of a manifest without an attached disk extent tree.
const BASE_ENCODED_LEN: usize = 8 + 4 + 1 + 2 + 8 + 1 + 32 + 33 + 33 + 1;

/// Guest/host CPU architecture recorded in a [`VividSnapshotManifest`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum VividArchTag {
    /// x86-64 Linux KVM machine.
    X86_64 = 1,
    /// arm64 Linux KVM machine.
    Aarch64 = 2,
}

impl VividArchTag {
    /// Returns the architecture tag for the current build target.
    pub(crate) const fn host() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            Self::X86_64
        }
        #[cfg(target_arch = "aarch64")]
        {
            Self::Aarch64
        }
    }

    fn from_byte(raw: u8) -> Result<Self, ManifestError> {
        match raw {
            1 => Ok(Self::X86_64),
            2 => Ok(Self::Aarch64),
            other => Err(ManifestError::UnknownArch(other)),
        }
    }
}

/// Errors returned while decoding a [`VividSnapshotManifest`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ManifestError {
    /// Leading 8-byte magic did not match `RVVM0001`.
    BadMagic,
    /// Format version was not [`MANIFEST_VERSION`].
    UnsupportedVersion(u32),
    /// Buffer ended before all expected fields were read.
    Truncated,
    /// Unexpected trailing bytes remained after the manifest payload.
    TrailingBytes,
    /// Architecture discriminant byte was not recognized.
    UnknownArch(u8),
    /// Boolean presence flag was neither `0` nor `1`.
    InvalidFlag(&'static str),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid Vivid snapshot manifest magic"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported Vivid snapshot manifest version {v}")
            }
            Self::Truncated => write!(f, "truncated Vivid snapshot manifest"),
            Self::TrailingBytes => write!(f, "trailing bytes in Vivid snapshot manifest"),
            Self::UnknownArch(b) => write!(f, "unknown Vivid snapshot architecture tag {b}"),
            Self::InvalidFlag(field) => {
                write!(f, "invalid Vivid snapshot manifest boolean flag: {field}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// Content-addressed manifest describing a captured Vivid VM snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VividSnapshotManifest {
    /// Architecture the snapshot was captured on.
    pub arch: VividArchTag,
    /// `SnapshotParts` bitmask captured in this snapshot.
    pub parts: u16,
    /// Guest RAM byte length.
    pub ram_bytes: u64,
    /// Number of vCPUs.
    pub vcpus: u8,
    /// SHA-256 digest of the host KVM machine view from the saved state header.
    pub machine_view_digest: [u8; 32],
    /// `BlobClass::Data` blob holding `HostMachine::save_state()` bytes.
    pub state_blob: BlobId,
    /// `BlobClass::Index` root blob of the guest RAM `ExtentTree`.
    pub ram_tree_blob: BlobId,
    /// Optional `BlobClass::Index` root blob of the writable disk `ExtentTree`.
    pub disk_tree_blob: Option<BlobId>,
    /// Logical byte length of the disk `ExtentTree` (`0` when `disk_tree_blob` is `None`).
    pub disk_bytes: u64,
}

impl VividSnapshotManifest {
    /// Encodes this manifest into its canonical little-endian binary representation.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let extra = if self.disk_tree_blob.is_some() {
            33 + 8
        } else {
            0
        };
        let mut out = Vec::with_capacity(BASE_ENCODED_LEN + extra);
        out.extend_from_slice(MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        out.push(self.arch as u8);
        out.extend_from_slice(&self.parts.to_le_bytes());
        out.extend_from_slice(&self.ram_bytes.to_le_bytes());
        out.push(self.vcpus);
        out.extend_from_slice(&self.machine_view_digest);
        out.extend_from_slice(&self.state_blob.to_bytes());
        out.extend_from_slice(&self.ram_tree_blob.to_bytes());
        match self.disk_tree_blob {
            None => out.push(0),
            Some(disk_blob) => {
                out.push(1);
                out.extend_from_slice(&disk_blob.to_bytes());
                out.extend_from_slice(&self.disk_bytes.to_le_bytes());
            }
        }
        out
    }

    /// Strictly decodes a version [`MANIFEST_VERSION`] manifest, rejecting trailing bytes.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, ManifestError> {
        let mut cur = Reader::new(bytes);
        let magic = cur.read_array::<8>()?;
        if &magic != MANIFEST_MAGIC {
            return Err(ManifestError::BadMagic);
        }
        let version = cur.read_u32()?;
        if version != MANIFEST_VERSION {
            return Err(ManifestError::UnsupportedVersion(version));
        }
        let arch = VividArchTag::from_byte(cur.read_u8()?)?;
        let parts = cur.read_u16()?;
        let ram_bytes = cur.read_u64()?;
        let vcpus = cur.read_u8()?;
        let machine_view_digest = cur.read_array::<32>()?;
        let state_blob = BlobId::from_bytes(cur.read_array::<33>()?);
        let ram_tree_blob = BlobId::from_bytes(cur.read_array::<33>()?);
        let (disk_tree_blob, disk_bytes) = match cur.read_u8()? {
            0 => (None, 0),
            1 => {
                let blob = BlobId::from_bytes(cur.read_array::<33>()?);
                let len = cur.read_u64()?;
                (Some(blob), len)
            }
            _ => return Err(ManifestError::InvalidFlag("has_disk_tree")),
        };
        cur.finish()?;
        Ok(Self {
            arch,
            parts,
            ram_bytes,
            vcpus,
            machine_view_digest,
            state_blob,
            ram_tree_blob,
            disk_tree_blob,
            disk_bytes,
        })
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], ManifestError> {
        let end = self.pos.checked_add(n).ok_or(ManifestError::Truncated)?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(ManifestError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ManifestError> {
        let slice = self.read_exact(N)?;
        slice.try_into().map_err(|_| ManifestError::Truncated)
    }

    fn read_u8(&mut self) -> Result<u8, ManifestError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, ManifestError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, ManifestError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, ManifestError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn finish(self) -> Result<(), ManifestError> {
        if self.pos != self.buf.len() {
            return Err(ManifestError::TrailingBytes);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "snapshot_manifest_test.rs"]
mod tests;
