use std::io;

use rvisor_kernel_net::wire::{
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_FRAME_META_LEN, NIC_FRAME_META_VERSION,
    NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta,
};
use rvisor_ring::{RingConfig, RingError, RingPairConfig};

use crate::nic::{
    MAX_NIC_PAYLOAD_LEN, NIC_FRAME_MAGIC, NicError, NicFrame, NicFrameFlags, VirtNicFrameHeader,
    is_supported_nic_version,
};

use super::ShmNicError;

// ============================================================================
// Wire Framing & `rvisor_kernel_net::wire::NicFrameMeta` Interoperability
// ============================================================================

pub(super) fn validate_nic_frame_meta(meta: &NicFrameMeta) -> Result<(), ShmNicError> {
    if meta.payload_len > NIC_MAX_GSO_PAYLOAD_LEN {
        return Err(ShmNicError::Ring(RingError::MessageTooLarge {
            len: meta.payload_len as usize,
            max: NIC_MAX_GSO_PAYLOAD_LEN as usize,
        }));
    }
    meta.validate()
        .map_err(|_| ShmNicError::Ring(RingError::Protocol("invalid NicFrameMeta")))
}

/// Convert a [`VirtNicFrameHeader`] to an interoperable [`NicFrameMeta`].
///
/// Validates all `NicFrameMeta` invariants, including `payload_len <= NIC_MAX_GSO_PAYLOAD_LEN`
/// (`65_536`) and `NIC_FLAG_GSO <-> gso_mss != 0`.
pub fn nic_frame_meta_from_header(
    header: &VirtNicFrameHeader,
    is_egress: bool,
) -> Result<NicFrameMeta, ShmNicError> {
    let mut flags: u16 = 0;
    if header.flags.contains(NicFrameFlags::CSUM_TX_PARTIAL) {
        flags |= NIC_FLAG_TX_CSUM;
    }
    if header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    if header.flags.is_gso() || header.gso_mss > 0 {
        flags |= NIC_FLAG_GSO;
    }
    if header.flags.contains(NicFrameFlags::DEDICATED_INGRESS) {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    if is_egress {
        flags |= NIC_FLAG_EGRESS;
    }

    let meta = NicFrameMeta::new(flags, header.gso_mss, header.payload_len);
    validate_nic_frame_meta(&meta)?;
    Ok(meta)
}

/// Convert a [`NicFrame`] to an interoperable [`NicFrameMeta`].
pub fn nic_frame_to_meta(frame: &NicFrame, is_egress: bool) -> Result<NicFrameMeta, ShmNicError> {
    let mut hdr = frame.header;
    hdr.payload_len = u32::try_from(frame.payload.len())
        .map_err(|_| ShmNicError::InvalidFrame(NicError::PayloadTooLarge(frame.payload.len())))?;
    nic_frame_meta_from_header(&hdr, is_egress)
}

/// Construct a [`NicFrame`] from a validated [`NicFrameMeta`] and raw IP packet bytes.
///
/// When `NIC_FLAG_GSO` is set, inspects the packet's IP version nibble (`6` -> `GSO_TCP_V6`,
/// otherwise `GSO_TCP_V4`) so downstream GSO segmentation handles IPv4 and IPv6 seamlessly.
pub fn nic_frame_from_meta(meta: NicFrameMeta, payload: Vec<u8>) -> Result<NicFrame, ShmNicError> {
    validate_nic_frame_meta(&meta)?;
    if payload.len() != meta.payload_len as usize {
        return Err(ShmNicError::Ring(RingError::Protocol(
            "NicFrameMeta payload_len does not match payload bytes",
        )));
    }
    let header = virt_header_from_meta(meta, &payload);
    Ok(NicFrame { header, payload })
}

#[inline]
pub(super) fn virt_header_from_meta(meta: NicFrameMeta, payload: &[u8]) -> VirtNicFrameHeader {
    let mut flags = NicFrameFlags::NORMAL;
    if (meta.flags & NIC_FLAG_TX_CSUM) != 0 {
        flags = flags.union(NicFrameFlags::CSUM_TX_PARTIAL);
    }
    if (meta.flags & NIC_FLAG_RX_CSUM) != 0 {
        flags = flags.union(NicFrameFlags::CSUM_RX_VERIFIED);
    }
    if (meta.flags & NIC_FLAG_GSO) != 0 {
        let is_v6 = payload.first().is_some_and(|b| (b >> 4) == 6);
        flags = flags.union(if is_v6 {
            NicFrameFlags::GSO_TCP_V6
        } else {
            NicFrameFlags::GSO_TCP_V4
        });
    }
    if (meta.flags & NIC_FLAG_DEDICATED_INGRESS) != 0 {
        flags = flags.union(NicFrameFlags::DEDICATED_INGRESS);
    }
    if (meta.flags & NIC_FLAG_CONTROL_ENDPOINT) != 0 {
        flags = flags.union(NicFrameFlags::CONTROL_ENDPOINT);
    }
    VirtNicFrameHeader::new(flags, meta.payload_len, meta.gso_mss)
}

/// Encode `frame` (stamping `seq` and `payload_len`) into reusable buffer `dst` using the canonical
/// 32-byte [`VirtNicFrameHeader`] wire layout.
pub fn encode_shm_frame_into(
    frame: &NicFrame,
    seq: u64,
    dst: &mut Vec<u8>,
) -> Result<(), ShmNicError> {
    if !is_supported_nic_version(frame.header.version) {
        return Err(ShmNicError::InvalidFrame(NicError::UnsupportedVersion(
            frame.header.version,
        )));
    }
    if frame.payload.len() > MAX_NIC_PAYLOAD_LEN {
        return Err(ShmNicError::InvalidFrame(NicError::PayloadTooLarge(
            frame.payload.len(),
        )));
    }
    let mut hdr = frame.header;
    hdr.payload_len = frame.payload.len() as u32;
    hdr.seq = seq;
    let hdr_bytes = hdr.encode()?;

    dst.clear();
    let total = VirtNicFrameHeader::WIRE_LEN + frame.payload.len();
    dst.reserve(total);
    dst.extend_from_slice(&hdr_bytes);
    dst.extend_from_slice(&frame.payload);
    Ok(())
}

/// Encode `frame` (stamping `seq` and `payload_len`) into a newly allocated wire buffer.
pub fn encode_shm_frame(frame: &NicFrame, seq: u64) -> Result<Vec<u8>, ShmNicError> {
    let mut out = Vec::with_capacity(VirtNicFrameHeader::WIRE_LEN + frame.payload.len());
    encode_shm_frame_into(frame, seq, &mut out)?;
    Ok(out)
}

/// Decode a single shared-memory ring message into `(VirtNicFrameHeader, payload_slice)` without
/// allocating.
///
/// Accepts both canonical [`VirtNicFrameHeader`] (`"RVNC"`) frames and [`NicFrameMeta`] frames,
/// enforcing exact message length and rejecting any malformed, truncated, trailing-garbage, or
/// oversized payload cleanly.
pub fn decode_shm_frame_ref(raw: &[u8]) -> Result<(VirtNicFrameHeader, &[u8]), ShmNicError> {
    if raw.len() >= 4 && raw[0..4] == NIC_FRAME_MAGIC {
        let header = VirtNicFrameHeader::decode(raw)?;
        let expected = VirtNicFrameHeader::WIRE_LEN + (header.payload_len as usize);
        if raw.len() < expected {
            return Err(ShmNicError::InvalidFrame(NicError::BufferTooShort {
                expected,
                actual: raw.len(),
            }));
        }
        if raw.len() > expected {
            return Err(ShmNicError::Ring(RingError::Protocol(
                "VirtNicFrameHeader frame contains trailing bytes beyond payload_len",
            )));
        }
        return Ok((header, &raw[VirtNicFrameHeader::WIRE_LEN..expected]));
    }

    if raw.len() >= NIC_FRAME_META_LEN {
        let ver = u16::from_le_bytes([raw[0], raw[1]]);
        if ver == NIC_FRAME_META_VERSION {
            let (meta, payload) = NicFrameMeta::decode_frame(raw).map_err(|_| {
                ShmNicError::Ring(RingError::Protocol("invalid NicFrameMeta frame"))
            })?;
            let header = virt_header_from_meta(meta, payload);
            return Ok((header, payload));
        }
    }

    if raw.len() < 4 {
        return Err(ShmNicError::InvalidFrame(NicError::BufferTooShort {
            expected: NIC_FRAME_META_LEN,
            actual: raw.len(),
        }));
    }
    let magic: [u8; 4] = [raw[0], raw[1], raw[2], raw[3]];
    Err(ShmNicError::InvalidFrame(NicError::InvalidMagic(magic)))
}

/// Decode a single shared-memory ring message into an owned [`NicFrame`].
pub fn decode_shm_frame(raw: &[u8]) -> Result<NicFrame, ShmNicError> {
    let (header, payload) = decode_shm_frame_ref(raw)?;
    Ok(NicFrame {
        header,
        payload: payload.to_vec(),
    })
}

pub(super) fn validate_nic_ring_config(cfg: &RingConfig) -> Result<(), ShmNicError> {
    cfg.validate()?;
    if (cfg.max_msg_len as usize) < VirtNicFrameHeader::WIRE_LEN {
        return Err(ShmNicError::InvalidConfig(
            "NIC ring max_msg_len must be at least VirtNicFrameHeader::WIRE_LEN (32 bytes)",
        ));
    }
    Ok(())
}

pub(super) fn validate_nic_pair_config(cfg: &RingPairConfig) -> Result<(), ShmNicError> {
    validate_nic_ring_config(&cfg.req)?;
    validate_nic_ring_config(&cfg.resp)?;
    Ok(())
}

pub(super) fn map_shm_err_to_nic_err(err: ShmNicError) -> NicError {
    match err {
        ShmNicError::InvalidFrame(e) => e,
        ShmNicError::Ring(RingError::Full) => NicError::RingFull,
        ShmNicError::Ring(RingError::MessageTooLarge { len, .. }) => {
            NicError::PayloadTooLarge(len.saturating_sub(VirtNicFrameHeader::WIRE_LEN))
        }
        ShmNicError::Ring(RingError::Io(e)) => NicError::Io(e),
        ShmNicError::Ring(other) => NicError::Io(io::Error::other(other.to_string())),
        ShmNicError::InvalidConfig(msg) => {
            NicError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
        }
    }
}
