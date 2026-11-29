//! Fixed-layout virtual NIC packet frame metadata (`NicFrameMeta`) for `rvisor-kernel-net`
//! and `rvisor-worker-switch` (Issue #11 / T5).
//!
//! Designed to prefix variable-length frames up to 64 KiB GSO/TSO segments crossing a
//! shared-memory [`RingConfig::nic_default`](crate::RingConfig::nic_default) ring pair.

use crate::error::RingError;

/// Current wire version of [`NicFrameMeta`].
pub const NIC_FRAME_META_VERSION: u16 = 1;

/// Minimum accepted wire version of [`NicFrameMeta`] (supports N and N-1).
pub const MIN_NIC_FRAME_META_VERSION: u16 = 1;

/// Fixed wire size of [`NicFrameMeta`] in bytes (16 bytes, 8-byte aligned, zero implicit padding).
pub const NIC_FRAME_META_LEN: usize = 16;

/// Maximum GSO/TSO TCP segment payload size (64 KiB).
pub const NIC_MAX_GSO_PAYLOAD_LEN: u32 = 65_536;

/// Default maximum message length for a virtual NIC ring (`NIC_FRAME_META_LEN + 65_536`).
pub const NIC_DEFAULT_MAX_MSG_LEN: u32 = (NIC_FRAME_META_LEN as u32) + NIC_MAX_GSO_PAYLOAD_LEN;

/// Default ring capacity for a virtual NIC ring (512 KiB, holding multiple 64 KiB GSO segments).
pub const NIC_DEFAULT_CAPACITY: u32 = 512 * 1024;

/// Flag: TX checksum offload requested by sender.
pub const NIC_FLAG_TX_CSUM: u16 = 1 << 0;
/// Flag: RX checksum validated / offloaded.
pub const NIC_FLAG_RX_CSUM: u16 = 1 << 1;
/// Flag: GSO / TSO segmentation offload present (`gso_mss` is valid).
pub const NIC_FLAG_GSO: u16 = 1 << 2;
/// Flag: frame belongs to dedicated-address ingress traffic.
pub const NIC_FLAG_DEDICATED_INGRESS: u16 = 1 << 3;
/// Flag: frame belongs to outbound egress traffic.
pub const NIC_FLAG_EGRESS: u16 = 1 << 4;
/// Flag: frame belongs to the warden control/exec endpoint.
pub const NIC_FLAG_CONTROL_ENDPOINT: u16 = 1 << 5;

const KNOWN_NIC_FLAGS: u16 = NIC_FLAG_TX_CSUM
    | NIC_FLAG_RX_CSUM
    | NIC_FLAG_GSO
    | NIC_FLAG_DEDICATED_INGRESS
    | NIC_FLAG_EGRESS
    | NIC_FLAG_CONTROL_ENDPOINT;

/// Fixed 16-byte little-endian metadata prefix for virtual NIC frames crossing `rvisor-ring`.
///
/// Wire layout:
/// - `0..2`: `version: u16` (`MIN_NIC_FRAME_META_VERSION..=NIC_FRAME_META_VERSION`)
/// - `2..4`: `flags: u16` (`NIC_FLAG_*` bitmask)
/// - `4..6`: `gso_mss: u16` (maximum segment size when `NIC_FLAG_GSO` is set, else `0`)
/// - `6..8`: reserved zero (`u16`)
/// - `8..12`: `payload_len: u32` (byte length of the packet immediately following this header)
/// - `12..16`: reserved zero (`u32`)
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct NicFrameMeta {
    pub version: u16,
    pub flags: u16,
    pub gso_mss: u16,
    pub payload_len: u32,
}

impl NicFrameMeta {
    /// Constructs a [`NicFrameMeta`] at [`NIC_FRAME_META_VERSION`]. Call [`Self::validate`] or
    /// [`Self::encode`] to validate flags, `gso_mss`, and `payload_len`.
    pub const fn new(flags: u16, gso_mss: u16, payload_len: u32) -> Self {
        Self {
            version: NIC_FRAME_META_VERSION,
            flags,
            gso_mss,
            payload_len,
        }
    }

    /// Validates version, flags, and GSO invariants.
    pub const fn validate(&self) -> Result<(), RingError> {
        if self.version < MIN_NIC_FRAME_META_VERSION || self.version > NIC_FRAME_META_VERSION {
            return Err(RingError::UnsupportedVersion {
                found: self.version,
                min: MIN_NIC_FRAME_META_VERSION,
                max: NIC_FRAME_META_VERSION,
            });
        }
        if (self.flags & !KNOWN_NIC_FLAGS) != 0 {
            return Err(RingError::Protocol("unknown NicFrameMeta flags"));
        }
        if (self.flags & NIC_FLAG_GSO) != 0 && self.gso_mss == 0 {
            return Err(RingError::Protocol("NIC_FLAG_GSO set with gso_mss == 0"));
        }
        if (self.flags & NIC_FLAG_GSO) == 0 && self.gso_mss != 0 {
            return Err(RingError::Protocol(
                "non-zero gso_mss without NIC_FLAG_GSO flag",
            ));
        }
        if self.payload_len > NIC_MAX_GSO_PAYLOAD_LEN {
            return Err(RingError::MessageTooLarge {
                len: self.payload_len as usize,
                max: NIC_MAX_GSO_PAYLOAD_LEN as usize,
            });
        }
        Ok(())
    }

    /// Encodes this metadata header into a fixed 16-byte little-endian array.
    pub fn encode(&self) -> Result<[u8; NIC_FRAME_META_LEN], RingError> {
        self.validate()?;
        let mut out = [0u8; NIC_FRAME_META_LEN];
        out[0..2].copy_from_slice(&self.version.to_le_bytes());
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..6].copy_from_slice(&self.gso_mss.to_le_bytes());
        // out[6..8] reserved zero
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        // out[12..16] reserved zero
        Ok(out)
    }

    /// Decodes a [`NicFrameMeta`] from the first 16 bytes of `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, RingError> {
        if bytes.len() < NIC_FRAME_META_LEN {
            return Err(RingError::Protocol(
                "NicFrameMeta buffer shorter than 16 bytes",
            ));
        }
        let version = u16::from_le_bytes([bytes[0], bytes[1]]);
        if !(MIN_NIC_FRAME_META_VERSION..=NIC_FRAME_META_VERSION).contains(&version) {
            return Err(RingError::UnsupportedVersion {
                found: version,
                min: MIN_NIC_FRAME_META_VERSION,
                max: NIC_FRAME_META_VERSION,
            });
        }
        let flags = u16::from_le_bytes([bytes[2], bytes[3]]);
        let gso_mss = u16::from_le_bytes([bytes[4], bytes[5]]);
        let reserved1 = u16::from_le_bytes([bytes[6], bytes[7]]);
        let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let reserved2 = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if reserved1 != 0 || reserved2 != 0 {
            return Err(RingError::Protocol(
                "non-zero reserved bytes in NicFrameMeta",
            ));
        }
        let meta = Self {
            version,
            flags,
            gso_mss,
            payload_len,
        };
        meta.validate()?;
        Ok(meta)
    }

    /// Encodes `self` followed by `packet` into a single framed ring message.
    pub fn encode_frame(&self, packet: &[u8]) -> Result<Vec<u8>, RingError> {
        if packet.len() != self.payload_len as usize {
            return Err(RingError::Protocol(
                "NicFrameMeta payload_len does not match packet length",
            ));
        }
        let hdr = self.encode()?;
        let mut out = Vec::with_capacity(NIC_FRAME_META_LEN + packet.len());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(packet);
        Ok(out)
    }

    /// Decodes a complete NIC ring message into `(meta, packet_slice)`.
    pub fn decode_frame(frame: &[u8]) -> Result<(Self, &[u8]), RingError> {
        let meta = Self::decode(frame)?;
        let expected = NIC_FRAME_META_LEN + (meta.payload_len as usize);
        if frame.len() != expected {
            return Err(RingError::Protocol(
                "NicFrameMeta frame byte length does not match payload_len",
            ));
        }
        Ok((meta, &frame[NIC_FRAME_META_LEN..]))
    }
}
