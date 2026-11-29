//! Virtual NIC frame metadata (`NicFrameMeta`) and zero-copy TX sink seam.
//!
//! Matches `rvisor_ring::nic::NicFrameMeta`'s exact 16-byte wire layout and flag
//! bits without depending on `rvisor-ring` (Repo Rule H1). `rvisor-warden` bridges
//! `rvisor-ring` shared-memory rings onto [`TxFrameSink`] and [`NicDevice`].

use rvisor_kernel_abi::errno::Errno;

/// Current wire version of [`NicFrameMeta`].
pub const NIC_FRAME_META_VERSION: u16 = 1;

/// Fixed wire size of [`NicFrameMeta`] in bytes (16 bytes, zero implicit padding).
pub const NIC_FRAME_META_LEN: usize = 16;

/// Maximum GSO/TSO TCP frame length (64 KiB).
pub const NIC_MAX_GSO_PAYLOAD_LEN: u32 = 65_536;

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

/// Fixed 16-byte little-endian metadata prefix matching `rvisor_ring::nic::NicFrameMeta`.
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
