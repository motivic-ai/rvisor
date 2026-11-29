//! Fixed-layout binary UDP tunnel headers shared between `rvisor-infra-edge`,
//! `rvisor-worker-switch`, and cross-region peer edges (L10).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rvisor_protocol::{JobId, PlacementEpoch, WireError, WorkerId};

use crate::crypto::{CryptoError, aead_open_in_place, aead_seal_in_place};

/// Magic bytes identifying an rvisor dataplane UDP tunnel frame (`"RVTN"`).
pub const TUNNEL_MAGIC: [u8; 4] = *b"RVTN";

/// Current dataplane tunnel header version.
pub const TUNNEL_VERSION: u8 = 1;

/// Packet came from or goes to a dedicated public address.
pub const TUNNEL_FLAG_DEDICATED_IP: u16 = 1 << 0;
/// Packet is an egress port-block return packet.
pub const TUNNEL_FLAG_EGRESS_RETURN: u16 = 1 << 1;
/// Packet is routed to the warden's dedicated control-plane prefix.
pub const TUNNEL_FLAG_CONTROL_PLANE: u16 = 1 << 2;
/// L10 hairpin relay: return traffic from origin region to remote worker region.
pub const TUNNEL_FLAG_HAIRPIN_RETURN: u16 = 1 << 3;
/// L10 hairpin relay: outbound reply from remote worker region back to origin region.
pub const TUNNEL_FLAG_HAIRPIN_OUTBOUND: u16 = 1 << 4;

/// Discriminant for UDP tunnel frames.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TunnelMessageType {
    /// Encapsulated inner IPv4/IPv6 packet between edge and worker switch.
    Data = 0,
    /// Worker switch notification that a sandbox moved to a newer `(worker, epoch)`.
    Moved = 1,
    /// Worker switch notification that the sandbox is not hosted on this worker.
    UnknownSandbox = 2,
    /// L10 authenticated and encrypted cross-region hairpin relay frame.
    HairpinEncap = 3,
}

impl TunnelMessageType {
    fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Data),
            1 => Ok(Self::Moved),
            2 => Ok(Self::UnknownSandbox),
            3 => Ok(Self::HairpinEncap),
            other => Err(WireError::InvalidDiscriminant {
                field: "tunnel_header.msg_type",
                value: other as u64,
            }),
        }
    }
}

/// Fixed 48-byte little-endian UDP tunnel header (naturally aligned, zero implicit padding).
///
/// Wire layout:
/// - `0..4`: `magic` (`"RVTN"`)
/// - `4`: `version` (`1`)
/// - `5`: `msg_type` ([`TunnelMessageType`])
/// - `6..8`: `flags: u16`
/// - `8..10`: `job_id.shard: u16`
/// - `10..12`: `src_region_id: u16`
/// - `12..14`: `dst_region_id: u16`
/// - `14..16`: `reserved0: u16` (0)
/// - `16..24`: `job_id.sequence: u64`
/// - `24..32`: `network_id: u64`
/// - `32..40`: `epoch: u64` ([`PlacementEpoch`])
/// - `40..44`: `payload_len: u32`
/// - `44..48`: `reserved1: u32` (0)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TunnelHeader {
    pub version: u8,
    pub msg_type: TunnelMessageType,
    pub flags: u16,
    pub job_id: JobId,
    pub src_region_id: u16,
    pub dst_region_id: u16,
    pub network_id: u64,
    pub epoch: PlacementEpoch,
    pub payload_len: u32,
}

impl TunnelHeader {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = 48;

    /// Construct a `Data` tunnel header.
    pub const fn data(
        job_id: JobId,
        network_id: u64,
        epoch: PlacementEpoch,
        src_region_id: u16,
        dst_region_id: u16,
        flags: u16,
        payload_len: u32,
    ) -> Self {
        Self {
            version: TUNNEL_VERSION,
            msg_type: TunnelMessageType::Data,
            flags,
            job_id,
            src_region_id,
            dst_region_id,
            network_id,
            epoch,
            payload_len,
        }
    }

    /// Encode this header into a fixed 48-byte little-endian array.
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        if self.version != TUNNEL_VERSION {
            return Err(WireError::UnsupportedVersion(self.version as u16));
        }
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..4].copy_from_slice(&TUNNEL_MAGIC);
        buf[4] = self.version;
        buf[5] = self.msg_type as u8;
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..10].copy_from_slice(&self.job_id.shard.to_le_bytes());
        buf[10..12].copy_from_slice(&self.src_region_id.to_le_bytes());
        buf[12..14].copy_from_slice(&self.dst_region_id.to_le_bytes());
        // buf[14..16] = 0
        buf[16..24].copy_from_slice(&self.job_id.sequence.to_le_bytes());
        buf[24..32].copy_from_slice(&self.network_id.to_le_bytes());
        buf[32..40].copy_from_slice(&self.epoch.0.to_le_bytes());
        buf[40..44].copy_from_slice(&self.payload_len.to_le_bytes());
        // buf[44..48] = 0
        Ok(buf)
    }

    /// Decode a 48-byte tunnel header from the front of `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        if magic != TUNNEL_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = bytes[4];
        if version != TUNNEL_VERSION {
            return Err(WireError::UnsupportedVersion(version as u16));
        }
        let msg_type = TunnelMessageType::from_u8(bytes[5])?;
        if bytes[14..16] != [0, 0] || bytes[44..48] != [0, 0, 0, 0] {
            return Err(WireError::NonZeroReserved("tunnel_header.reserved"));
        }
        let flags = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        let shard = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
        let src_region_id = u16::from_le_bytes(bytes[10..12].try_into().unwrap());
        let dst_region_id = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
        let sequence = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let network_id = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let epoch = PlacementEpoch(u64::from_le_bytes(bytes[32..40].try_into().unwrap()));
        let payload_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        Ok(Self {
            version,
            msg_type,
            flags,
            job_id: JobId::new(shard, sequence),
            src_region_id,
            dst_region_id,
            network_id,
            epoch,
            payload_len,
        })
    }
}

/// Fixed 40-byte payload for [`TunnelMessageType::Moved`] replies from a worker switch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MovedPayload {
    pub new_worker_id: WorkerId,
    pub new_epoch: PlacementEpoch,
    pub new_region_id: u16,
    pub new_worker_addr: SocketAddr,
}

impl MovedPayload {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = 40;

    /// Encode this `Moved` payload into 40 little-endian bytes.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..8].copy_from_slice(&self.new_worker_id.to_le_bytes());
        buf[8..16].copy_from_slice(&self.new_epoch.0.to_le_bytes());
        buf[16..18].copy_from_slice(&self.new_region_id.to_le_bytes());
        match self.new_worker_addr {
            SocketAddr::V4(v4) => {
                buf[18] = 4;
                buf[20..22].copy_from_slice(&v4.port().to_le_bytes());
                buf[24..28].copy_from_slice(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                buf[18] = 6;
                buf[20..22].copy_from_slice(&v6.port().to_le_bytes());
                buf[24..40].copy_from_slice(&v6.ip().octets());
            }
        }
        buf
    }

    /// Decode a 40-byte `Moved` payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if bytes[19] != 0 || bytes[22..24] != [0, 0] {
            return Err(WireError::NonZeroReserved("moved_payload.reserved"));
        }
        let new_worker_id = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let new_epoch = PlacementEpoch(u64::from_le_bytes(bytes[8..16].try_into().unwrap()));
        let new_region_id = u16::from_le_bytes(bytes[16..18].try_into().unwrap());
        let port = u16::from_le_bytes(bytes[20..22].try_into().unwrap());
        let ip = match bytes[18] {
            4 => {
                if bytes[28..40].iter().any(|&b| b != 0) {
                    return Err(WireError::NonZeroReserved("moved_payload.ipv4_pad"));
                }
                IpAddr::V4(Ipv4Addr::new(bytes[24], bytes[25], bytes[26], bytes[27]))
            }
            6 => {
                let octets: [u8; 16] = bytes[24..40].try_into().unwrap();
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "moved_payload.addr_family",
                    value: v as u64,
                });
            }
        };
        Ok(Self {
            new_worker_id,
            new_epoch,
            new_region_id,
            new_worker_addr: SocketAddr::new(ip, port),
        })
    }
}

/// Encode a complete `Data` tunnel datagram (`TunnelHeader || inner_packet`) into `out`.
pub fn encode_data_frame_into(
    header: &TunnelHeader,
    inner_packet: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    let mut hdr = *header;
    hdr.payload_len = inner_packet.len() as u32;
    let raw_hdr = hdr.encode()?;
    out.clear();
    out.reserve(TunnelHeader::WIRE_LEN + inner_packet.len());
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(inner_packet);
    Ok(())
}

/// Encode a complete `Moved` control frame (`TunnelHeader || MovedPayload`).
pub fn encode_moved_frame(
    job_id: JobId,
    network_id: u64,
    src_region_id: u16,
    dst_region_id: u16,
    moved: &MovedPayload,
) -> Result<[u8; TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN], WireError> {
    let hdr = TunnelHeader {
        version: TUNNEL_VERSION,
        msg_type: TunnelMessageType::Moved,
        flags: 0,
        job_id,
        src_region_id,
        dst_region_id,
        network_id,
        epoch: moved.new_epoch,
        payload_len: MovedPayload::WIRE_LEN as u32,
    };
    let mut out = [0u8; TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN];
    out[..TunnelHeader::WIRE_LEN].copy_from_slice(&hdr.encode()?);
    out[TunnelHeader::WIRE_LEN..].copy_from_slice(&moved.encode());
    Ok(out)
}

/// Encode a complete `UnknownSandbox` control frame.
pub fn encode_unknown_sandbox_frame(
    job_id: JobId,
    network_id: u64,
    epoch: PlacementEpoch,
    src_region_id: u16,
    dst_region_id: u16,
) -> Result<[u8; TunnelHeader::WIRE_LEN], WireError> {
    let hdr = TunnelHeader {
        version: TUNNEL_VERSION,
        msg_type: TunnelMessageType::UnknownSandbox,
        flags: 0,
        job_id,
        src_region_id,
        dst_region_id,
        network_id,
        epoch,
        payload_len: 0,
    };
    hdr.encode()
}

/// Overhead of the L10 hairpin AEAD envelope beyond the 48-byte `TunnelHeader`:
/// `key_id(2) + reserved(2) + seq(8) + tag(16) = 28` bytes.
pub const HAIRPIN_AEAD_OVERHEAD: usize = 12 + 16;

/// Errors when sealing or opening an L10 cross-region hairpin frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HairpinError {
    Wire(WireError),
    Crypto(CryptoError),
    WrongMessageType,
}

impl From<WireError> for HairpinError {
    fn from(e: WireError) -> Self {
        Self::Wire(e)
    }
}

impl From<CryptoError> for HairpinError {
    fn from(e: CryptoError) -> Self {
        Self::Crypto(e)
    }
}

fn hairpin_nonce(src_region_id: u16, key_id: u16, seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0..2].copy_from_slice(&src_region_id.to_le_bytes());
    nonce[2..4].copy_from_slice(&key_id.to_le_bytes());
    nonce[4..12].copy_from_slice(&seq.to_le_bytes());
    nonce
}

/// Seal an inner IP packet into an L10 authenticated & encrypted `HairpinEncap` UDP frame.
///
/// Layout: `TunnelHeader (48B) || key_id (2B) || reserved (2B) || seq (8B) || ciphertext (N) || tag (16B)`.
/// The 60-byte prefix (`TunnelHeader || key_id || reserved || seq`) is authenticated as AEAD AAD.
pub fn seal_hairpin_frame(
    header: &TunnelHeader,
    key: &[u8; 32],
    key_id: u16,
    seq: u64,
    plaintext: &[u8],
) -> Result<Vec<u8>, HairpinError> {
    let mut hdr = *header;
    hdr.msg_type = TunnelMessageType::HairpinEncap;
    hdr.payload_len = (HAIRPIN_AEAD_OVERHEAD + plaintext.len()) as u32;
    let raw_hdr = hdr.encode()?;

    let mut out =
        Vec::with_capacity(TunnelHeader::WIRE_LEN + HAIRPIN_AEAD_OVERHEAD + plaintext.len());
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(&key_id.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    let ct_start = out.len();
    out.extend_from_slice(plaintext);

    let nonce = hairpin_nonce(hdr.src_region_id, key_id, seq);
    let (aad, ct) = out.split_at_mut(ct_start);
    let tag = aead_seal_in_place(key, &nonce, aad, ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Parsed metadata from an unopened `HairpinEncap` frame (before decrypting).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HairpinEnvelopeMeta {
    pub header: TunnelHeader,
    pub key_id: u16,
    pub seq: u64,
}

/// Inspect the unencrypted AAD prefix of a `HairpinEncap` frame so the receiver can
/// select the peer region's key and check the replay window before decrypting.
pub fn peek_hairpin_meta(frame: &[u8]) -> Result<HairpinEnvelopeMeta, HairpinError> {
    let header = TunnelHeader::decode(frame)?;
    if header.msg_type != TunnelMessageType::HairpinEncap {
        return Err(HairpinError::WrongMessageType);
    }
    let min_len = TunnelHeader::WIRE_LEN + HAIRPIN_AEAD_OVERHEAD;
    if frame.len() < min_len {
        return Err(HairpinError::Wire(WireError::BufferTooShort {
            expected: min_len,
            actual: frame.len(),
        }));
    }
    let expected_total = TunnelHeader::WIRE_LEN + header.payload_len as usize;
    if frame.len() < expected_total || header.payload_len < HAIRPIN_AEAD_OVERHEAD as u32 {
        return Err(HairpinError::Wire(WireError::BufferTooShort {
            expected: expected_total,
            actual: frame.len(),
        }));
    }
    let prefix = &frame[TunnelHeader::WIRE_LEN..TunnelHeader::WIRE_LEN + 12];
    if prefix[2..4] != [0, 0] {
        return Err(HairpinError::Wire(WireError::NonZeroReserved(
            "hairpin.reserved",
        )));
    }
    let key_id = u16::from_le_bytes(prefix[0..2].try_into().unwrap());
    let seq = u64::from_le_bytes(prefix[4..12].try_into().unwrap());
    Ok(HairpinEnvelopeMeta {
        header,
        key_id,
        seq,
    })
}

/// Authenticate and decrypt an L10 `HairpinEncap` frame, returning `(meta, plaintext)`.
pub fn open_hairpin_frame(
    frame: &[u8],
    key: &[u8; 32],
) -> Result<(HairpinEnvelopeMeta, Vec<u8>), HairpinError> {
    let meta = peek_hairpin_meta(frame)?;
    let total_len = TunnelHeader::WIRE_LEN + meta.header.payload_len as usize;
    let aad_len = TunnelHeader::WIRE_LEN + 12;
    let tag_start = total_len - 16;

    let aad = &frame[..aad_len];
    let mut plaintext = frame[aad_len..tag_start].to_vec();
    let tag: [u8; 16] = frame[tag_start..total_len].try_into().unwrap();
    let nonce = hairpin_nonce(meta.header.src_region_id, meta.key_id, meta.seq);

    aead_open_in_place(key, &nonce, aad, &mut plaintext, &tag)?;
    Ok((meta, plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_header_and_moved_roundtrip() {
        let hdr = TunnelHeader::data(
            JobId::new(7, 42),
            999,
            PlacementEpoch(12),
            1,
            2,
            TUNNEL_FLAG_EGRESS_RETURN,
            128,
        );
        let raw = hdr.encode().unwrap();
        assert_eq!(TunnelHeader::decode(&raw).unwrap(), hdr);

        let moved = MovedPayload {
            new_worker_id: 55,
            new_epoch: PlacementEpoch(13),
            new_region_id: 2,
            new_worker_addr: "127.0.0.1:45678".parse().unwrap(),
        };
        let frame = encode_moved_frame(JobId::new(7, 42), 999, 1, 2, &moved).unwrap();
        let dec_hdr = TunnelHeader::decode(&frame).unwrap();
        assert_eq!(dec_hdr.msg_type, TunnelMessageType::Moved);
        let dec_moved = MovedPayload::decode(&frame[TunnelHeader::WIRE_LEN..]).unwrap();
        assert_eq!(dec_moved, moved);
    }

    #[test]
    fn hairpin_aead_roundtrip_and_tamper_rejection() {
        let key = [0x42u8; 32];
        let hdr = TunnelHeader::data(
            JobId::new(3, 1001),
            77,
            PlacementEpoch(5),
            1,
            2,
            TUNNEL_FLAG_HAIRPIN_RETURN,
            0,
        );
        let payload = b"raw-ipv4-packet-payload-bytes";
        let mut sealed = seal_hairpin_frame(&hdr, &key, 9, 12345, payload).unwrap();

        let (meta, opened) = open_hairpin_frame(&sealed, &key).unwrap();
        assert_eq!(meta.header.job_id, JobId::new(3, 1001));
        assert_eq!(meta.key_id, 9);
        assert_eq!(meta.seq, 12345);
        assert_eq!(opened, payload);

        // Tamper AAD (epoch byte) -> rejected
        sealed[32] ^= 0x01;
        assert!(matches!(
            open_hairpin_frame(&sealed, &key),
            Err(HairpinError::Crypto(CryptoError::AuthenticationFailed))
        ));
    }
}
