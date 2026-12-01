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

/// Payload version of a [`ColdBootSpec`] carrying [`ColdBootOptions`].
pub const COLD_BOOT_SPEC_VERSION_OPTIONS: u16 = 3;

/// Maximum byte length of a [`ColdBootOptions`] path (`cwd` or volume mount path).
pub const MAX_SPEC_PATH_BYTES: usize = 4096;

/// Maximum byte length of [`ColdBootOptions::user`].
pub const MAX_SPEC_USER_BYTES: usize = 256;

/// Maximum byte length of [`ColdBootOptions::net_policy`].
pub const MAX_SPEC_NET_POLICY_BYTES: usize = 64 * 1024;

/// Maximum number of volume mounts in [`ColdBootOptions::volume_mounts`].
pub const MAX_SPEC_VOLUME_MOUNTS: usize = 16;

const SPEC_FLAG_TTY: u32 = 1;
const SPEC_FLAG_EXPORT_ROOT: u32 = 1 << 1;
const SPEC_FLAGS_V3_MASK: u32 = SPEC_FLAG_TTY | SPEC_FLAG_EXPORT_ROOT;

const MOUNT_FLAG_READ_ONLY: u32 = 1;

const SECTION_TAG_CWD: u16 = 1;
const SECTION_TAG_USER: u16 = 2;
const SECTION_TAG_NET_POLICY: u16 = 3;
const SECTION_TAG_VOLUME_MOUNTS: u16 = 4;

enum ColdBootSpecVersion {
    V1,
    V2,
    V3,
}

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

/// Optional cold-boot sandbox settings encoded in a version-3 [`ColdBootSpec`] payload.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ColdBootOptions {
    /// Guest working directory of the entry program (absolute path).
    ///
    /// Paths are compared byte for byte and not normalised here; the reader (API and warden)
    /// owns path normalisation (and, for mount paths, uniqueness after normalisation and
    /// refusing `/` as a mount point).
    pub cwd: Option<String>,
    /// Guest user of the entry program, in Dockerfile `USER` syntax (`name`, `uid`, `uid:gid`, ...); the warden resolves it.
    pub user: Option<String>,
    /// Export the guest's root filesystem as a new image when the guest exits.
    pub export_root: bool,
    /// Network policy bytes, opaque to this crate (owned and versioned by the network swath).
    pub net_policy: Option<Vec<u8>>,
    /// Shared volumes to mount, in mount order.
    pub volume_mounts: Vec<VolumeMountSpec>,
}

/// A shared volume mount attached to a cold-boot sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeMountSpec {
    pub volume_id: u64,
    /// Absolute guest mount path.
    ///
    /// Paths are compared byte for byte and not normalised here; the reader (API and warden)
    /// owns normalisation, uniqueness after normalisation, and refusing `/` as a mount point.
    pub path: String,
    pub read_only: bool,
}

impl ColdBootOptions {
    /// Returns `true` when every option is unset (canonical encoding uses payload version 1 or 2).
    pub fn is_default(&self) -> bool {
        self.cwd.is_none()
            && self.user.is_none()
            && !self.export_root
            && self.net_policy.is_none()
            && self.volume_mounts.is_empty()
    }
}

/// Cold-boot sandbox specification stored as an [`IndexKind::Spec`] index blob.
///
/// The referenced `image` [`BlobId`] is placed in `refs[0]` of the enclosing [`IndexEnvelope`]
/// so garbage collection and replication discover the image reference without parsing the
/// payload.
///
/// Payload (little-endian): `version: u16`, `image_ref_index: u32`, `argv` and `env` as
/// `count: u32` then `len: u32` + UTF-8 bytes per string. With default [`ColdBootOptions`], a
/// spec with no flag set is version [`COLD_BOOT_SPEC_VERSION`] and ends there; a spec with
/// `tty` set is version [`COLD_BOOT_SPEC_VERSION_FLAGS`] and ends with `flags: u32` (bit 0:
/// `tty`). When any [`ColdBootOptions`] field is set, version [`COLD_BOOT_SPEC_VERSION_OPTIONS`]
/// appends `flags: u32` (bit 0: `tty`, bit 1: `export_root`), `section_count: u16`, and strictly
/// ascending `(tag: u16, len: u32, body)` sections (`1`: `cwd`, `2`: `user`, `3`: `net_policy`,
/// `4`: `volume_mounts`, whose body is `count: u16` followed per mount by `volume_id: u64`,
/// `flags: u32` with bit 0 `read_only`, `path_len: u16`, and UTF-8 path bytes). Each
/// `(ColdBootSpec, ColdBootOptions)` pair has exactly one encoding.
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

    /// Wrap this spec and its [`ColdBootOptions`] into an [`IndexEnvelope`] of kind
    /// [`IndexKind::Spec`] with `self.image` stored at `refs[0]`.
    ///
    /// Default options encode identically to [`ColdBootSpec::to_envelope`] (version 1 or 2).
    pub fn to_envelope_with_options(
        &self,
        options: &ColdBootOptions,
    ) -> Result<IndexEnvelope, BlobError> {
        validate_options(options)?;
        if options.is_default() {
            return self.to_envelope();
        }
        validate_ref_id(&self.image)?;

        let mut flags = if self.tty { SPEC_FLAG_TTY } else { 0 };
        if options.export_root {
            flags |= SPEC_FLAG_EXPORT_ROOT;
        }
        let section_count = u16::from(options.cwd.is_some())
            + u16::from(options.user.is_some())
            + u16::from(options.net_policy.is_some())
            + u16::from(!options.volume_mounts.is_empty());

        let mut payload = Vec::new();
        payload.extend_from_slice(&COLD_BOOT_SPEC_VERSION_OPTIONS.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes()); // image_ref_index = 0
        encode_string_list(&mut payload, &self.argv)?;
        encode_string_list(&mut payload, &self.env)?;
        payload.extend_from_slice(&flags.to_le_bytes());
        payload.extend_from_slice(&section_count.to_le_bytes());

        if let Some(cwd) = &options.cwd {
            encode_section(&mut payload, SECTION_TAG_CWD, cwd.as_bytes())?;
        }
        if let Some(user) = &options.user {
            encode_section(&mut payload, SECTION_TAG_USER, user.as_bytes())?;
        }
        if let Some(net_policy) = &options.net_policy {
            encode_section(&mut payload, SECTION_TAG_NET_POLICY, net_policy)?;
        }
        if !options.volume_mounts.is_empty() {
            let mounts_body = encode_volume_mounts(&options.volume_mounts)?;
            encode_section(&mut payload, SECTION_TAG_VOLUME_MOUNTS, &mounts_body)?;
        }

        Ok(IndexEnvelope::new(
            IndexKind::Spec,
            vec![self.image],
            payload,
        ))
    }

    /// Decode a [`ColdBootSpec`] from an [`IndexEnvelope`], validating kind, version,
    /// `image_ref_index`, UTF-8 strings, and absence of trailing bytes.
    ///
    /// Rejects payload version [`COLD_BOOT_SPEC_VERSION_OPTIONS`] (version 3) with
    /// [`BlobError::UnsupportedVersion`] so callers that do not handle [`ColdBootOptions`] fail
    /// closed; use [`ColdBootSpec::from_envelope_with_options`] to decode version-3 specs.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        Self::decode_envelope(env, false).map(|(spec, _)| spec)
    }

    /// Decode a [`ColdBootSpec`] and its [`ColdBootOptions`] from an [`IndexEnvelope`].
    pub fn from_envelope_with_options(
        env: &IndexEnvelope,
    ) -> Result<(Self, ColdBootOptions), BlobError> {
        Self::decode_envelope(env, true)
    }

    fn decode_envelope(
        env: &IndexEnvelope,
        allow_options: bool,
    ) -> Result<(Self, ColdBootOptions), BlobError> {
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

        let spec_version = match u16::from_le_bytes([payload[0], payload[1]]) {
            COLD_BOOT_SPEC_VERSION => ColdBootSpecVersion::V1,
            COLD_BOOT_SPEC_VERSION_FLAGS => ColdBootSpecVersion::V2,
            COLD_BOOT_SPEC_VERSION_OPTIONS if allow_options => ColdBootSpecVersion::V3,
            version => {
                return Err(BlobError::UnsupportedVersion {
                    kind: "cold_boot_spec",
                    version,
                });
            }
        };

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
        let (flags, options) = match spec_version {
            ColdBootSpecVersion::V1 => (0u32, ColdBootOptions::default()),
            ColdBootSpecVersion::V2 => {
                let flags = read_u32(payload, &mut cursor)?;
                if flags == 0 || flags & !SPEC_FLAG_TTY != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold_boot_spec version {COLD_BOOT_SPEC_VERSION_FLAGS} has flags {flags:#x}"
                    )));
                }
                (flags, ColdBootOptions::default())
            }
            ColdBootSpecVersion::V3 => {
                let flags = read_u32(payload, &mut cursor)?;
                if flags & !SPEC_FLAGS_V3_MASK != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold_boot_spec version {COLD_BOOT_SPEC_VERSION_OPTIONS} has flags {flags:#x}"
                    )));
                }
                let export_root = flags & SPEC_FLAG_EXPORT_ROOT != 0;
                let options = decode_options(payload, &mut cursor, export_root)?;
                (flags, options)
            }
        };
        if cursor != payload.len() {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec has {} trailing bytes",
                payload.len() - cursor
            )));
        }
        validate_options(&options)?;

        Ok((
            Self {
                image,
                argv,
                env: env_vars,
                tty: flags & SPEC_FLAG_TTY != 0,
            },
            options,
        ))
    }

    /// Encode this spec directly into its full [`IndexEnvelope`] wire bytes.
    pub fn encode(&self) -> Result<Vec<u8>, BlobError> {
        self.to_envelope()?.encode()
    }

    /// Encode this spec and its [`ColdBootOptions`] directly into full [`IndexEnvelope`] wire
    /// bytes.
    pub fn encode_with_options(&self, options: &ColdBootOptions) -> Result<Vec<u8>, BlobError> {
        self.to_envelope_with_options(options)?.encode()
    }

    /// Decode a [`ColdBootSpec`] directly from [`IndexEnvelope`] wire bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, BlobError> {
        let env = IndexEnvelope::decode(bytes)?;
        Self::from_envelope(&env)
    }

    /// Decode a [`ColdBootSpec`] and its [`ColdBootOptions`] directly from [`IndexEnvelope`]
    /// wire bytes.
    pub fn decode_with_options(bytes: &[u8]) -> Result<(Self, ColdBootOptions), BlobError> {
        let env = IndexEnvelope::decode(bytes)?;
        Self::from_envelope_with_options(&env)
    }
}

fn validate_options(options: &ColdBootOptions) -> Result<(), BlobError> {
    if let Some(cwd) = &options.cwd {
        validate_spec_path(cwd, "cwd")?;
    }
    if let Some(user) = &options.user {
        if user.is_empty() {
            return Err(BlobError::InvalidFormat(
                "cold_boot_spec user must not be empty".into(),
            ));
        }
        if user.len() > MAX_SPEC_USER_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec user length {} exceeds max {MAX_SPEC_USER_BYTES}",
                user.len()
            )));
        }
        if user.as_bytes().contains(&0) {
            return Err(BlobError::InvalidFormat(
                "cold_boot_spec user must not contain NUL".into(),
            ));
        }
    }
    if let Some(policy) = &options.net_policy {
        if policy.is_empty() {
            return Err(BlobError::InvalidFormat(
                "cold_boot_spec net_policy must not be empty".into(),
            ));
        }
        if policy.len() > MAX_SPEC_NET_POLICY_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec net_policy length {} exceeds max {MAX_SPEC_NET_POLICY_BYTES}",
                policy.len()
            )));
        }
    }
    if options.volume_mounts.len() > MAX_SPEC_VOLUME_MOUNTS {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec volume_mounts count {} exceeds max {MAX_SPEC_VOLUME_MOUNTS}",
            options.volume_mounts.len()
        )));
    }
    for (i, mount) in options.volume_mounts.iter().enumerate() {
        validate_spec_path(&mount.path, "volume_mounts.path")?;
        if options.volume_mounts[..i]
            .iter()
            .any(|prev| prev.path == mount.path)
        {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec duplicate volume mount path {:?}",
                mount.path
            )));
        }
    }
    Ok(())
}

fn validate_spec_path(path: &str, field: &'static str) -> Result<(), BlobError> {
    if path.is_empty() {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec {field} must not be empty"
        )));
    }
    if !path.starts_with('/') {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec {field} must be an absolute path"
        )));
    }
    if path.len() > MAX_SPEC_PATH_BYTES {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec {field} length {} exceeds max {MAX_SPEC_PATH_BYTES}",
            path.len()
        )));
    }
    if path.as_bytes().contains(&0) {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec {field} must not contain NUL"
        )));
    }
    Ok(())
}

fn encode_section(out: &mut Vec<u8>, tag: u16, body: &[u8]) -> Result<(), BlobError> {
    let len = u32::try_from(body.len()).map_err(|_| {
        BlobError::InvalidFormat("cold_boot_spec section length exceeds u32".into())
    })?;
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

fn encode_volume_mounts(mounts: &[VolumeMountSpec]) -> Result<Vec<u8>, BlobError> {
    let count = u16::try_from(mounts.len()).map_err(|_| {
        BlobError::InvalidFormat("cold_boot_spec volume_mounts count exceeds u16".into())
    })?;
    let mut body = Vec::new();
    body.extend_from_slice(&count.to_le_bytes());
    for mount in mounts {
        let flags = if mount.read_only {
            MOUNT_FLAG_READ_ONLY
        } else {
            0
        };
        let path_len = u16::try_from(mount.path.len()).map_err(|_| {
            BlobError::InvalidFormat("cold_boot_spec volume mount path exceeds u16".into())
        })?;
        body.extend_from_slice(&mount.volume_id.to_le_bytes());
        body.extend_from_slice(&flags.to_le_bytes());
        body.extend_from_slice(&path_len.to_le_bytes());
        body.extend_from_slice(mount.path.as_bytes());
    }
    Ok(body)
}

fn decode_options(
    payload: &[u8],
    cursor: &mut usize,
    export_root: bool,
) -> Result<ColdBootOptions, BlobError> {
    let section_count = read_u16(payload, cursor)?;
    if !export_root && section_count == 0 {
        return Err(BlobError::InvalidFormat(
            "cold_boot_spec version 3 has no options set".into(),
        ));
    }

    let mut options = ColdBootOptions {
        export_root,
        ..ColdBootOptions::default()
    };
    let mut prev_tag: Option<u16> = None;

    for _ in 0..section_count {
        let tag = read_u16(payload, cursor)?;
        let len = read_u32(payload, cursor)? as usize;
        if let Some(prev) = prev_tag
            && tag <= prev
        {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec section tags not strictly ascending: {tag} after {prev}"
            )));
        }
        prev_tag = Some(tag);
        if len == 0 {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec section tag {tag} has zero length"
            )));
        }
        let end = cursor.checked_add(len).ok_or_else(|| {
            BlobError::InvalidFormat("cold_boot_spec section length overflow".into())
        })?;
        if end > payload.len() {
            return Err(BlobError::BufferTooShort {
                expected: end,
                actual: payload.len(),
            });
        }
        let body = &payload[*cursor..end];
        *cursor = end;

        match tag {
            SECTION_TAG_CWD => {
                if body.len() > MAX_SPEC_PATH_BYTES {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold_boot_spec cwd length {} exceeds max {MAX_SPEC_PATH_BYTES}",
                        body.len()
                    )));
                }
                let s = std::str::from_utf8(body)
                    .map_err(|_| BlobError::InvalidFormat("invalid UTF-8 in cwd".into()))?;
                options.cwd = Some(s.to_owned());
            }
            SECTION_TAG_USER => {
                if body.len() > MAX_SPEC_USER_BYTES {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold_boot_spec user length {} exceeds max {MAX_SPEC_USER_BYTES}",
                        body.len()
                    )));
                }
                let s = std::str::from_utf8(body)
                    .map_err(|_| BlobError::InvalidFormat("invalid UTF-8 in user".into()))?;
                options.user = Some(s.to_owned());
            }
            SECTION_TAG_NET_POLICY => {
                if body.len() > MAX_SPEC_NET_POLICY_BYTES {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold_boot_spec net_policy length {} exceeds max {MAX_SPEC_NET_POLICY_BYTES}",
                        body.len()
                    )));
                }
                options.net_policy = Some(body.to_vec());
            }
            SECTION_TAG_VOLUME_MOUNTS => {
                options.volume_mounts = decode_volume_mounts(body)?;
            }
            _ => {
                return Err(BlobError::InvalidFormat(format!(
                    "unknown cold_boot_spec section tag {tag}"
                )));
            }
        }
    }

    Ok(options)
}

fn decode_volume_mounts(body: &[u8]) -> Result<Vec<VolumeMountSpec>, BlobError> {
    let mut cursor = 0usize;
    let count = read_u16(body, &mut cursor)? as usize;
    if count == 0 || count > MAX_SPEC_VOLUME_MOUNTS {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec volume_mounts count {count} out of range 1..={MAX_SPEC_VOLUME_MOUNTS}"
        )));
    }
    let mut mounts = Vec::with_capacity(count);
    for _ in 0..count {
        let volume_id = read_u64(body, &mut cursor)?;
        let flags = read_u32(body, &mut cursor)?;
        if flags & !MOUNT_FLAG_READ_ONLY != 0 {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec volume mount has unknown flags {flags:#x}"
            )));
        }
        let path_len = read_u16(body, &mut cursor)? as usize;
        let path_end = cursor
            .checked_add(path_len)
            .ok_or_else(|| BlobError::InvalidFormat("volume mount path length overflow".into()))?;
        if path_end > body.len() {
            return Err(BlobError::BufferTooShort {
                expected: path_end,
                actual: body.len(),
            });
        }
        if path_len > MAX_SPEC_PATH_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "cold_boot_spec volume_mounts.path length {path_len} exceeds max {MAX_SPEC_PATH_BYTES}"
            )));
        }
        let path = std::str::from_utf8(&body[cursor..path_end])
            .map_err(|_| BlobError::InvalidFormat("invalid UTF-8 in volume_mounts.path".into()))?
            .to_owned();
        cursor = path_end;
        mounts.push(VolumeMountSpec {
            volume_id,
            path,
            read_only: flags & MOUNT_FLAG_READ_ONLY != 0,
        });
    }
    if cursor != body.len() {
        return Err(BlobError::InvalidFormat(format!(
            "cold_boot_spec volume_mounts section has {} trailing bytes",
            body.len() - cursor
        )));
    }
    Ok(mounts)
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

fn read_u16(payload: &[u8], cursor: &mut usize) -> Result<u16, BlobError> {
    let end = cursor
        .checked_add(2)
        .ok_or_else(|| BlobError::InvalidFormat("cursor overflow".into()))?;
    if end > payload.len() {
        return Err(BlobError::BufferTooShort {
            expected: end,
            actual: payload.len(),
        });
    }
    let val = u16::from_le_bytes(payload[*cursor..end].try_into().expect("2 bytes"));
    *cursor = end;
    Ok(val)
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

fn read_u64(payload: &[u8], cursor: &mut usize) -> Result<u64, BlobError> {
    let end = cursor
        .checked_add(8)
        .ok_or_else(|| BlobError::InvalidFormat("cursor overflow".into()))?;
    if end > payload.len() {
        return Err(BlobError::BufferTooShort {
            expected: end,
            actual: payload.len(),
        });
    }
    let val = u64::from_le_bytes(payload[*cursor..end].try_into().expect("8 bytes"));
    *cursor = end;
    Ok(val)
}
