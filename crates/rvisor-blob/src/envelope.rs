//! Fixed index-blob envelope (`RVIX`) and cold-boot [`ColdBootSpec`] payload codec.
//!
//! Every reference to another blob MUST appear in an [`IndexEnvelope`]'s `refs` list so
//! garbage collection, replication, and inspection traverse blob graphs from headers alone
//! without parsing opaque payloads.

use rvisor_protocol::BlobId;

use crate::error::BlobError;
use crate::{ENVELOPE_MAGIC, ENVELOPE_VERSION, MIN_ENVELOPE_VERSION};

/// Fixed binary header size of an [`IndexEnvelope`] (`magic + version + kind + ref_count + flags`).
pub const ENVELOPE_HEADER_LEN: usize = 16;

/// Payload version of a [`ColdBootSpec`] with no flag set.
pub const COLD_BOOT_SPEC_VERSION: u16 = 1;

/// Payload version of a [`ColdBootSpec`] with a trailing non-zero `flags: u32`.
pub const COLD_BOOT_SPEC_VERSION_FLAGS: u16 = 2;

const SPEC_FLAG_TTY: u32 = 1;

/// Index-blob kind encoded in an [`IndexEnvelope`] header.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u16)]
pub enum IndexKind {
    Manifest = 1,
    Spec = 2,
    ImageIndex = 3,
    TableImageIndex = 4,
    ExtentTreeNode = 5,
    VolumeTreeNode = 6,
    WorkingSetList = 7,
    BuildIndex = 8,
}

impl IndexKind {
    /// Decode an [`IndexKind`] from its little-endian `u16` wire discriminant.
    pub const fn from_u16(v: u16) -> Result<Self, BlobError> {
        match v {
            1 => Ok(Self::Manifest),
            2 => Ok(Self::Spec),
            3 => Ok(Self::ImageIndex),
            4 => Ok(Self::TableImageIndex),
            5 => Ok(Self::ExtentTreeNode),
            6 => Ok(Self::VolumeTreeNode),
            7 => Ok(Self::WorkingSetList),
            8 => Ok(Self::BuildIndex),
            other => Err(BlobError::InvalidDiscriminant {
                field: "index_envelope.kind",
                value: other as u64,
            }),
        }
    }
}

/// Validate that a referenced [`BlobId`] is non-zero and carries a valid algorithm tag.
fn validate_ref_id(id: &BlobId) -> Result<(), BlobError> {
    if id.is_zero() {
        return Err(BlobError::InvalidFormat(
            "index envelope contains zero BlobId reference".into(),
        ));
    }
    let _alg = id.tag.algorithm()?;
    Ok(())
}

/// Fixed header envelope shared by every [`BlobClass::Index`](rvisor_protocol::BlobClass::Index) blob.
///
/// Wire layout (all integers little-endian):
/// - `0..4`: [`ENVELOPE_MAGIC`] (`b"RVIX"`)
/// - `4..6`: `version: u16` (`MIN_ENVELOPE_VERSION..=ENVELOPE_VERSION`)
/// - `6..8`: `kind: u16` ([`IndexKind`])
/// - `8..12`: `ref_count: u32`
/// - `12..16`: `flags: u32` (reserved, must be `0`)
/// - `16..16 + ref_count * 33`: `refs` (33-byte [`BlobId::to_bytes`] entries)
/// - remaining bytes: opaque `payload`
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexEnvelope {
    pub version: u16,
    pub kind: IndexKind,
    pub refs: Vec<BlobId>,
    pub payload: Vec<u8>,
}

impl IndexEnvelope {
    /// Create a new [`IndexEnvelope`] at [`ENVELOPE_VERSION`].
    pub fn new(kind: IndexKind, refs: Vec<BlobId>, payload: Vec<u8>) -> Self {
        Self {
            version: ENVELOPE_VERSION,
            kind,
            refs,
            payload,
        }
    }

    /// Encode this envelope into its binary wire format.
    pub fn encode(&self) -> Result<Vec<u8>, BlobError> {
        if !(MIN_ENVELOPE_VERSION..=ENVELOPE_VERSION).contains(&self.version) {
            return Err(BlobError::UnsupportedVersion {
                kind: "index_envelope",
                version: self.version,
            });
        }
        let ref_count = u32::try_from(self.refs.len())
            .map_err(|_| BlobError::InvalidFormat("index envelope ref_count exceeds u32".into()))?;
        for id in &self.refs {
            validate_ref_id(id)?;
        }

        let refs_bytes = self
            .refs
            .len()
            .checked_mul(BlobId::WIRE_LEN)
            .ok_or_else(|| BlobError::InvalidFormat("index envelope size overflow".into()))?;
        let total = ENVELOPE_HEADER_LEN
            .checked_add(refs_bytes)
            .and_then(|n| n.checked_add(self.payload.len()))
            .ok_or_else(|| BlobError::InvalidFormat("index envelope size overflow".into()))?;

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&ENVELOPE_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&(self.kind as u16).to_le_bytes());
        out.extend_from_slice(&ref_count.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved flags
        for id in &self.refs {
            out.extend_from_slice(&id.to_bytes());
        }
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode a full [`IndexEnvelope`] (header, references, and payload).
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let (version, kind, refs, payload_offset) = parse_header_and_refs(bytes)?;
        Ok(Self {
            version,
            kind,
            refs,
            payload: bytes[payload_offset..].to_vec(),
        })
    }

    /// Extract the [`IndexKind`] and referenced [`BlobId`]s from the envelope header alone
    /// without parsing or copying the opaque payload.
    pub fn parse_refs(bytes: &[u8]) -> Result<(IndexKind, Vec<BlobId>), BlobError> {
        let (_version, kind, refs, _payload_offset) = parse_header_and_refs(bytes)?;
        Ok((kind, refs))
    }
}

fn parse_header_and_refs(bytes: &[u8]) -> Result<(u16, IndexKind, Vec<BlobId>, usize), BlobError> {
    if bytes.len() < ENVELOPE_HEADER_LEN {
        return Err(BlobError::BufferTooShort {
            expected: ENVELOPE_HEADER_LEN,
            actual: bytes.len(),
        });
    }

    let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
    if magic != ENVELOPE_MAGIC {
        return Err(BlobError::InvalidMagic {
            expected: ENVELOPE_MAGIC,
            actual: magic,
        });
    }

    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if !(MIN_ENVELOPE_VERSION..=ENVELOPE_VERSION).contains(&version) {
        return Err(BlobError::UnsupportedVersion {
            kind: "index_envelope",
            version,
        });
    }

    let kind = IndexKind::from_u16(u16::from_le_bytes([bytes[6], bytes[7]]))?;
    let ref_count = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")) as usize;
    let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes"));
    if flags != 0 {
        return Err(BlobError::NonZeroFlags {
            kind: "index_envelope",
            flags,
        });
    }

    let refs_bytes = ref_count
        .checked_mul(BlobId::WIRE_LEN)
        .ok_or_else(|| BlobError::InvalidFormat("index envelope ref_count overflow".into()))?;
    let payload_offset = ENVELOPE_HEADER_LEN
        .checked_add(refs_bytes)
        .ok_or_else(|| BlobError::InvalidFormat("index envelope header size overflow".into()))?;
    if bytes.len() < payload_offset {
        return Err(BlobError::BufferTooShort {
            expected: payload_offset,
            actual: bytes.len(),
        });
    }

    let mut refs = Vec::with_capacity(ref_count);
    let (ref_chunks, _) =
        bytes[ENVELOPE_HEADER_LEN..payload_offset].as_chunks::<{ BlobId::WIRE_LEN }>();
    for &arr in ref_chunks {
        let id = BlobId::from_bytes(arr);
        validate_ref_id(&id)?;
        refs.push(id);
    }

    Ok((version, kind, refs, payload_offset))
}

/// Cold-boot sandbox specification stored as an [`IndexKind::Spec`] index blob.
///
/// The referenced `image` [`BlobId`] is placed in `refs[0]` of the enclosing [`IndexEnvelope`]
/// so garbage collection and replication discover the image reference without parsing the
/// payload.
///
/// Payload (little-endian): `version: u16`, `image_ref_index: u32`, `argv` and `env` as
/// `count: u32` then `len: u32` + UTF-8 bytes per string. A spec with no flag set is version
/// [`COLD_BOOT_SPEC_VERSION`] and ends there; a spec with a flag set is version
/// [`COLD_BOOT_SPEC_VERSION_FLAGS`] and ends with `flags: u32` (bit 0: `tty`). Each spec has
/// exactly one encoding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColdBootSpec {
    pub image: BlobId,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    /// The guest's fds 0, 1 and 2 are a terminal.
    pub tty: bool,
}

impl ColdBootSpec {
    /// Wrap this spec into an [`IndexEnvelope`] of kind [`IndexKind::Spec`] with `self.image`
    /// stored at `refs[0]`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        validate_ref_id(&self.image)?;

        let flags = if self.tty { SPEC_FLAG_TTY } else { 0 };
        let version = if flags == 0 {
            COLD_BOOT_SPEC_VERSION
        } else {
            COLD_BOOT_SPEC_VERSION_FLAGS
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&version.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes()); // image_ref_index = 0
        encode_string_list(&mut payload, &self.argv)?;
        encode_string_list(&mut payload, &self.env)?;
        if flags != 0 {
            payload.extend_from_slice(&flags.to_le_bytes());
        }

        Ok(IndexEnvelope::new(
            IndexKind::Spec,
            vec![self.image],
            payload,
        ))
    }

    /// Decode a [`ColdBootSpec`] from an [`IndexEnvelope`], validating kind, version,
    /// `image_ref_index`, UTF-8 strings, and absence of trailing bytes.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::Spec {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::Spec envelope, got {:?}",
                env.kind
            )));
        }

        let payload = &env.payload;
        if payload.len() < 6 {
            return Err(BlobError::BufferTooShort {
                expected: 6,
                actual: payload.len(),
            });
        }

        let spec_version = u16::from_le_bytes([payload[0], payload[1]]);
        if spec_version != COLD_BOOT_SPEC_VERSION && spec_version != COLD_BOOT_SPEC_VERSION_FLAGS {
            return Err(BlobError::UnsupportedVersion {
                kind: "cold_boot_spec",
                version: spec_version,
            });
        }

        let image_ref_index =
            u32::from_le_bytes(payload[2..6].try_into().expect("4 bytes")) as usize;
        let image = *env.refs.get(image_ref_index).ok_or_else(|| {
            BlobError::InvalidFormat(format!(
                "cold_boot_spec image_ref_index {image_ref_index} out of bounds (refs.len() == {})",
                env.refs.len()
            ))
        })?;
        validate_ref_id(&image)?;

        let mut cursor = 6usize;
        let argv = decode_string_list(payload, &mut cursor, "argv")?;
        let env_vars = decode_string_list(payload, &mut cursor, "env")?;
        let flags = if spec_version == COLD_BOOT_SPEC_VERSION_FLAGS {
            let flags = read_u32(payload, &mut cursor)?;
            if flags == 0 || flags & !SPEC_FLAG_TTY != 0 {
                return Err(BlobError::InvalidFormat(format!(
                    "cold_boot_spec version {spec_version} has flags {flags:#x}"
                )));
            }
            flags
        } else {
            0
        };
        if cursor != payload.len() {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec has {} trailing bytes",
                payload.len() - cursor
            )));
        }

        Ok(Self {
            image,
            argv,
            env: env_vars,
            tty: flags & SPEC_FLAG_TTY != 0,
        })
    }

    /// Encode this spec directly into its full [`IndexEnvelope`] wire bytes.
    pub fn encode(&self) -> Result<Vec<u8>, BlobError> {
        self.to_envelope()?.encode()
    }

    /// Decode a [`ColdBootSpec`] directly from [`IndexEnvelope`] wire bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let env = IndexEnvelope::decode(bytes)?;
        Self::from_envelope(&env)
    }
}

fn encode_string_list(out: &mut Vec<u8>, items: &[String]) -> Result<(), BlobError> {
    let count = u32::try_from(items.len())
        .map_err(|_| BlobError::InvalidFormat("string list count exceeds u32".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for item in items {
        let len = u32::try_from(item.len())
            .map_err(|_| BlobError::InvalidFormat("string length exceeds u32".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(item.as_bytes());
    }
    Ok(())
}

fn decode_string_list(
    payload: &[u8],
    cursor: &mut usize,
    field: &'static str,
) -> Result<Vec<String>, BlobError> {
    let count = read_u32(payload, cursor)? as usize;
    let remaining = payload.len() - *cursor;
    // Every encoded string consumes at least 4 bytes for its length prefix.
    if count > remaining / 4 {
        return Err(BlobError::BufferTooShort {
            expected: *cursor + count.saturating_mul(4),
            actual: payload.len(),
        });
    }

    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let len = read_u32(payload, cursor)? as usize;
        let end = cursor
            .checked_add(len)
            .ok_or_else(|| BlobError::InvalidFormat(format!("{field} string length overflow")))?;
        if end > payload.len() {
            return Err(BlobError::BufferTooShort {
                expected: end,
                actual: payload.len(),
            });
        }
        let s = std::str::from_utf8(&payload[*cursor..end])
            .map_err(|_| BlobError::InvalidFormat(format!("invalid UTF-8 in {field}")))?;
        items.push(s.to_owned());
        *cursor = end;
    }
    Ok(items)
}

fn read_u32(payload: &[u8], cursor: &mut usize) -> Result<u32, BlobError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| BlobError::InvalidFormat("cursor overflow".into()))?;
    if end > payload.len() {
        return Err(BlobError::BufferTooShort {
            expected: end,
            actual: payload.len(),
        });
    }
    let val = u32::from_le_bytes(payload[*cursor..end].try_into().expect("4 bytes"));
    *cursor = end;
    Ok(val)
}
