//! Virtual NIC frame metadata (`NicFrameMeta`) and zero-copy TX sink seam.
//!
//! Canonical 16-byte little-endian metadata prefix for variable-length virtual NIC frames
//! (up to 64 KiB GSO/TSO segments) crossing shared-memory `rvisor-ring` pairs between
//! `rvisor-worker-switch` and `rvisor-warden`, without depending on `rvisor-ring` (Repo Rule H1).
//! `rvisor-warden` bridges `rvisor-ring` shared-memory rings onto [`TxFrameSink`] and [`NicDevice`].

use rvisor_kernel_abi::errno::Errno;

/// Current wire version of [`NicFrameMeta`].
pub const NIC_FRAME_META_VERSION: u16 = 1;

/// Fixed wire size of [`NicFrameMeta`] in bytes (16 bytes, 8-byte aligned, zero implicit padding).
pub const NIC_FRAME_META_LEN: usize = 16;

/// Maximum GSO/TSO TCP frame length (64 KiB).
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
/// Flag: frame belongs to dedicated-address ingress traffic (bypasses egress NAT).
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

/// Checksum calculation mode for RX/TX paths.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ChecksumMode {
    /// Compute and verify full RFC 1071 IPv4/TCP/UDP/ICMP checksums in software.
    #[default]
    Software,
    /// Checksums offloaded to virtual NIC / worker switch (`NIC_FLAG_TX_CSUM` / `NIC_FLAG_RX_CSUM`).
    Offloaded,
}

/// Fixed 16-byte little-endian metadata prefix for virtual NIC frames crossing `rvisor-ring`.
///
/// Wire layout:
/// - `0..2`: `version: u16` (`NIC_FRAME_META_VERSION`)
/// - `2..4`: `flags: u16` (`NIC_FLAG_*` bitmask)
/// - `4..6`: `gso_mss: u16` (maximum segment size when `NIC_FLAG_GSO` is set, else `0`)
/// - `6..8`: reserved zero (`u16`)
/// - `8..12`: `payload_len: u32` (byte length of the packet immediately following this header)
/// - `12..16`: reserved zero (`u32`)
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct NicFrameMeta {
    pub version: u16,
    pub flags: u16,
    pub gso_mss: u16,
    pub payload_len: u32,
}

impl NicFrameMeta {
    #[inline]
    pub const fn new(flags: u16, gso_mss: u16, payload_len: u32) -> Self {
        Self {
            version: NIC_FRAME_META_VERSION,
            flags,
            gso_mss,
            payload_len,
        }
    }

    #[inline]
    pub const fn has_flag(self, flag: u16) -> bool {
        (self.flags & flag) != 0
    }

    pub const fn validate(&self) -> Result<(), Errno> {
        if self.version != NIC_FRAME_META_VERSION {
            return Err(Errno::EINVAL);
        }
        if (self.flags & !KNOWN_NIC_FLAGS) != 0 {
            return Err(Errno::EINVAL);
        }
        if (self.flags & NIC_FLAG_GSO) != 0 && self.gso_mss == 0 {
            return Err(Errno::EINVAL);
        }
        if (self.flags & NIC_FLAG_GSO) == 0 && self.gso_mss != 0 {
            return Err(Errno::EINVAL);
        }
        if self.payload_len > NIC_MAX_GSO_PAYLOAD_LEN {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<[u8; NIC_FRAME_META_LEN], Errno> {
        self.validate()?;
        let mut out = [0u8; NIC_FRAME_META_LEN];
        out[0..2].copy_from_slice(&self.version.to_le_bytes());
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..6].copy_from_slice(&self.gso_mss.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Errno> {
        if bytes.len() < NIC_FRAME_META_LEN {
            return Err(Errno::EINVAL);
        }
        let version = u16::from_le_bytes([bytes[0], bytes[1]]);
        let flags = u16::from_le_bytes([bytes[2], bytes[3]]);
        let gso_mss = u16::from_le_bytes([bytes[4], bytes[5]]);
        let r1 = u16::from_le_bytes([bytes[6], bytes[7]]);
        let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let r2 = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if r1 != 0 || r2 != 0 {
            return Err(Errno::EINVAL);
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
    pub fn encode_frame(&self, packet: &[u8]) -> Result<Vec<u8>, Errno> {
        let mut out = Vec::with_capacity(NIC_FRAME_META_LEN + packet.len());
        self.encode_frame_into(packet, &mut out)?;
        Ok(out)
    }

    /// Encodes `self` followed by `packet` into a reusable `dst` buffer without reallocating
    /// when `dst` already has sufficient capacity.
    pub fn encode_frame_into(&self, packet: &[u8], dst: &mut Vec<u8>) -> Result<(), Errno> {
        if packet.len() != self.payload_len as usize {
            return Err(Errno::EINVAL);
        }
        let hdr = self.encode()?;
        dst.clear();
        dst.reserve(NIC_FRAME_META_LEN + packet.len());
        dst.extend_from_slice(&hdr);
        dst.extend_from_slice(packet);
        Ok(())
    }

    /// Decodes a complete NIC ring message into `(meta, packet_slice)` without copying.
    pub fn decode_frame(frame: &[u8]) -> Result<(Self, &[u8]), Errno> {
        let meta = Self::decode(frame)?;
        let expected = NIC_FRAME_META_LEN + (meta.payload_len as usize);
        if frame.len() != expected {
            return Err(Errno::EINVAL);
        }
        Ok((meta, &frame[NIC_FRAME_META_LEN..]))
    }
}

/// Zero-allocation TX emission target.
///
/// The stack calls [`TxFrameSink::emit_in_place`] with the exact packet byte length
/// and a closure that serializes L3/L4 headers and scatter-gather extent payload slices
/// directly into the destination slice (e.g. a pre-mapped `rvisor-ring` descriptor or
/// reusable frame buffer) with zero intermediate scratch copies or per-packet allocations.
pub trait TxFrameSink {
    /// Reserve a writable slice of `len` bytes for a packet tagged with `meta` and invoke
    /// `writer` to populate it. Returns `true` if the frame was accepted, `false` if the
    /// sink is full (backpressure).
    fn emit_in_place<F>(&mut self, meta: NicFrameMeta, len: usize, writer: F) -> bool
    where
        F: FnOnce(&mut [u8]);
}

/// Captured TX frame for tests and virtual links.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturedFrame {
    pub meta: NicFrameMeta,
    pub bytes: Vec<u8>,
}

/// Simple `Vec`-backed [`TxFrameSink`] collecting frames with metadata.
#[derive(Clone, Debug, Default)]
pub struct VecTxSink {
    pub frames: Vec<CapturedFrame>,
    pub max_frames: Option<usize>,
}

impl VecTxSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cap(max_frames: usize) -> Self {
        Self {
            frames: Vec::with_capacity(max_frames.min(256)),
            max_frames: Some(max_frames),
        }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

impl TxFrameSink for VecTxSink {
    #[inline]
    fn emit_in_place<F>(&mut self, meta: NicFrameMeta, len: usize, writer: F) -> bool
    where
        F: FnOnce(&mut [u8]),
    {
        if let Some(cap) = self.max_frames
            && self.frames.len() >= cap
        {
            return false;
        }
        let mut bytes = vec![0u8; len];
        writer(&mut bytes);
        self.frames.push(CapturedFrame { meta, bytes });
        true
    }
}

/// Pre-allocated contiguous arena TX sink for zero-allocation batch rings and benchmarks.
///
/// Stores frames sequentially inside one flat pre-allocated byte slab (`[u8]`) plus a
/// compact `(meta, offset, len)` descriptor ring — mirroring `rvisor-ring` shared-memory
/// ring semantics with zero heap allocation on the steady-state TX fast path!
#[derive(Clone, Debug)]
pub struct SlabTxSink {
    slab: Vec<u8>,
    write_pos: usize,
    descriptors: Vec<(NicFrameMeta, usize, usize)>,
}

impl SlabTxSink {
    pub fn with_capacity(slab_bytes: usize, max_frames: usize) -> Self {
        Self {
            slab: vec![0u8; slab_bytes],
            write_pos: 0,
            descriptors: Vec::with_capacity(max_frames),
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.write_pos = 0;
        self.descriptors.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (NicFrameMeta, &[u8])> {
        self.descriptors
            .iter()
            .map(|&(meta, off, len)| (meta, &self.slab[off..off + len]))
    }

    #[inline]
    pub fn frame_bytes(&self, idx: usize) -> (NicFrameMeta, &[u8]) {
        let (meta, off, len) = self.descriptors[idx];
        (meta, &self.slab[off..off + len])
    }
}

impl TxFrameSink for SlabTxSink {
    #[inline]
    fn emit_in_place<F>(&mut self, meta: NicFrameMeta, len: usize, writer: F) -> bool
    where
        F: FnOnce(&mut [u8]),
    {
        if self.write_pos + len > self.slab.len() {
            return false;
        }
        let start = self.write_pos;
        let end = start + len;
        writer(&mut self.slab[start..end]);
        self.write_pos = end;
        self.descriptors.push((meta, start, len));
        true
    }
}

/// Optional device bridge trait implemented by `rvisor-warden` over `rvisor-ring`.
pub trait NicDevice {
    fn mtu(&self) -> u32;
    fn tx_checksum_offload(&self) -> bool;
    fn rx_checksum_offload(&self) -> bool;
    fn gso_enabled(&self) -> bool;
    fn rx_consumer_idx(&self) -> u64;
    fn set_rx_consumer_idx(&mut self, idx: u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nic_frame_meta_constants() {
        assert_eq!(NIC_FRAME_META_VERSION, 1);
        assert_eq!(NIC_FRAME_META_LEN, 16);
        assert_eq!(NIC_MAX_GSO_PAYLOAD_LEN, 65_536);
        assert_eq!(NIC_DEFAULT_MAX_MSG_LEN, 65_552);
        assert_eq!(NIC_DEFAULT_CAPACITY, 512 * 1024);
    }

    #[test]
    fn nic_frame_meta_encode_decode_roundtrip() {
        let payload = b"hello virtual nic";
        let meta = NicFrameMeta::new(
            NIC_FLAG_TX_CSUM | NIC_FLAG_GSO | NIC_FLAG_EGRESS,
            1448,
            payload.len() as u32,
        );
        let framed = meta.encode_frame(payload).expect("encode_frame");
        assert_eq!(framed.len(), NIC_FRAME_META_LEN + payload.len());
        let (decoded_meta, decoded_pkt) =
            NicFrameMeta::decode_frame(&framed).expect("decode_frame");
        assert_eq!(decoded_meta, meta);
        assert_eq!(decoded_pkt, payload);

        let mut reuse = vec![0xAA; 8];
        meta.encode_frame_into(payload, &mut reuse)
            .expect("encode_frame_into");
        assert_eq!(reuse, framed);
    }

    #[test]
    fn nic_frame_meta_validation_errors() {
        // Unsupported version.
        let mut bad_ver = NicFrameMeta::new(0, 0, 10);
        bad_ver.version = 2;
        assert_eq!(bad_ver.validate(), Err(Errno::EINVAL));

        // Unknown flags.
        let bad_flags = NicFrameMeta::new(1 << 15, 0, 10);
        assert_eq!(bad_flags.validate(), Err(Errno::EINVAL));

        // GSO without MSS.
        let gso_zero_mss = NicFrameMeta::new(NIC_FLAG_GSO, 0, 10);
        assert_eq!(gso_zero_mss.validate(), Err(Errno::EINVAL));

        // Non-zero MSS without GSO.
        let mss_no_gso = NicFrameMeta::new(0, 1460, 10);
        assert_eq!(mss_no_gso.validate(), Err(Errno::EINVAL));

        // Oversized payload_len.
        let oversized = NicFrameMeta::new(0, 0, NIC_MAX_GSO_PAYLOAD_LEN + 1);
        assert_eq!(oversized.validate(), Err(Errno::EINVAL));

        // Packet length mismatch on encode_frame.
        let meta = NicFrameMeta::new(0, 0, 4);
        assert_eq!(meta.encode_frame(b"123"), Err(Errno::EINVAL));

        // Truncated and trailing-byte frames on decode_frame.
        let valid = meta.encode_frame(b"1234").expect("encode_frame");
        assert_eq!(NicFrameMeta::decode_frame(&valid[..15]), Err(Errno::EINVAL));
        assert_eq!(
            NicFrameMeta::decode_frame(&valid[..valid.len() - 1]),
            Err(Errno::EINVAL)
        );
        let mut trailing = valid.clone();
        trailing.push(0);
        assert_eq!(NicFrameMeta::decode_frame(&trailing), Err(Errno::EINVAL));

        // Non-zero reserved bytes.
        let mut bad_r1 = valid.clone();
        bad_r1[6] = 1;
        assert_eq!(NicFrameMeta::decode_frame(&bad_r1), Err(Errno::EINVAL));
        let mut bad_r2 = valid;
        bad_r2[12] = 1;
        assert_eq!(NicFrameMeta::decode_frame(&bad_r2), Err(Errno::EINVAL));
    }
}
