//! The edge shares the 48-byte RVTN [`TunnelHeader`] (version 2), 40-byte
//! [`MovedPayload`], empty `UnknownSandbox` payload and 32-byte intra-region
//! HMAC-SHA256 trailer with the worker switch.
//!
//! Between regional edges, a `HairpinEncap` datagram carries the header, a
//! 26-byte [`RelayEnvelopePrefix`], the ciphertext and a 16-byte Poly1305 tag.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rvisor_protocol::{JobId, PlacementEpoch, WireError, WorkerId};

use crate::crypto::{
    CryptoError, RelaySubkey, aead_open_in_place_appended, aead_seal_in_place, hmac_sha256,
    hmac_sha256_parts, verify_hmac_sha256_parts,
};

pub use rvisor_protocol::wire::rvtn::{
    AEAD_TAG_LEN, FLAG_AUTHENTICATED, FLAG_CONTROL_ENDPOINT, FLAG_DEDICATED_INGRESS,
    FLAG_EDGE_INGRESS, FLAG_EGRESS_OUTBOUND, FLAG_EGRESS_RETURN, FLAG_ENCRYPTED,
    FLAG_HAIRPIN_OUTBOUND, FLAG_HAIRPIN_RETURN, HMAC_TRAILER_LEN, MAX_TUNNEL_PAYLOAD_LEN,
    MOVED_PAYLOAD_LEN, MSG_TYPE_DATA, MSG_TYPE_HAIRPIN_ENCAP, MSG_TYPE_MOVED,
    MSG_TYPE_UNKNOWN_SANDBOX, TUNNEL_HEADER_LEN, TUNNEL_MAGIC, TUNNEL_PROTOCOL_VERSION,
};

/// Convenience alias for [`TUNNEL_PROTOCOL_VERSION`].
pub const TUNNEL_VERSION: u8 = TUNNEL_PROTOCOL_VERSION;

/// Fixed wire size of [`RelayEnvelopePrefix`] (`key_id: 2 + sender: 16 + seq: 8`).
pub const AEAD_ENVELOPE_PREFIX_LEN: usize = 26;

/// Total wire overhead of an encrypted AEAD envelope beyond the 48-byte `TunnelHeader`:
/// `RelayEnvelopePrefix (26 B) + Poly1305 tag (16 B) = 42 B`.
pub const AEAD_ENVELOPE_OVERHEAD: usize = AEAD_ENVELOPE_PREFIX_LEN + AEAD_TAG_LEN;

/// Convenience alias for [`AEAD_ENVELOPE_OVERHEAD`].
pub const HAIRPIN_AEAD_OVERHEAD: usize = AEAD_ENVELOPE_OVERHEAD;

/// Domain label for the same-region tunnel MAC key.
pub const INTRA_REGION_MAC_LABEL: &[u8] = b"rvisor intra-region tunnel mac";

/// Derive the HMAC-SHA256 key for authenticating same-region tunnel frames.
pub fn intra_region_mac_key(tunnel_key: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(tunnel_key, INTRA_REGION_MAC_LABEL)
}

/// Returns `true` if `version` is the supported RVTN protocol version (`2`).
#[inline]
pub const fn is_supported_tunnel_version(version: u8) -> bool {
    version == TUNNEL_PROTOCOL_VERSION
}

/// Canonical bitflags carried in [`TunnelHeader::flags`] (bytes `6..8`).
///
/// Bit positions are identical across `rvisor-worker-switch` and `rvisor-infra-edge`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct TunnelFlags(pub u16);

impl TunnelFlags {
    /// No optional flags set.
    pub const NONE: Self = Self(0);
    /// Packet came from or goes to a dedicated public address.
    pub const DEDICATED_INGRESS: Self = Self(FLAG_DEDICATED_INGRESS);
    /// Packet is an egress port-block return packet (edge -> switch).
    pub const EGRESS_RETURN: Self = Self(FLAG_EGRESS_RETURN);
    /// Packet is routed to the warden's dedicated control-plane prefix (`fd00:7276:0001::/48`).
    pub const CONTROL_ENDPOINT: Self = Self(FLAG_CONTROL_ENDPOINT);
    /// L10 hairpin relay: return traffic from origin region to remote worker region.
    pub const HAIRPIN_RETURN: Self = Self(FLAG_HAIRPIN_RETURN);
    /// L10 hairpin relay: outbound reply from remote worker region back to origin region.
    pub const HAIRPIN_OUTBOUND: Self = Self(FLAG_HAIRPIN_OUTBOUND);
    /// Outbound internet egress packet (switch -> edge).
    pub const EGRESS_OUTBOUND: Self = Self(FLAG_EGRESS_OUTBOUND);
    /// Payload is encrypted & authenticated with RFC 8439 ChaCha20-Poly1305 AEAD.
    pub const ENCRYPTED: Self = Self(FLAG_ENCRYPTED);
    /// Header + payload are authenticated with a 32-byte intra-region HMAC-SHA256 trailer.
    pub const AUTHENTICATED: Self = Self(FLAG_AUTHENTICATED);
    /// Edge-initiated ingress packet (edge -> switch) or its reply (switch -> edge).
    pub const EDGE_INGRESS: Self = Self(FLAG_EDGE_INGRESS);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Discriminant for canonical UDP tunnel frames (`TunnelHeader` byte 5).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TunnelMessageType {
    /// Encapsulated inner IPv4/IPv6 packet between edge and worker switch.
    Data = MSG_TYPE_DATA,
    /// Worker switch notification that a sandbox moved to a newer `(worker, epoch)`.
    Moved = MSG_TYPE_MOVED,
    /// Worker switch notification that the sandbox is not hosted on this worker.
    UnknownSandbox = MSG_TYPE_UNKNOWN_SANDBOX,
    /// L10 authenticated and encrypted cross-region hairpin relay frame.
    HairpinEncap = MSG_TYPE_HAIRPIN_ENCAP,
}

impl TunnelMessageType {
    /// Decode a wire discriminant byte into a [`TunnelMessageType`].
    #[inline]
    pub const fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            MSG_TYPE_DATA => Ok(Self::Data),
            MSG_TYPE_MOVED => Ok(Self::Moved),
            MSG_TYPE_UNKNOWN_SANDBOX => Ok(Self::UnknownSandbox),
            MSG_TYPE_HAIRPIN_ENCAP => Ok(Self::HairpinEncap),
            other => Err(WireError::InvalidDiscriminant {
                field: "tunnel_header.msg_type",
                value: other as u64,
            }),
        }
    }
}

/// Fixed 48-byte little-endian canonical UDP tunnel header (naturally aligned, zero implicit padding).
///
/// Wire layout:
/// - `0..4`: `magic: [u8; 4]` (`"RVTN"`)
/// - `4`: `version: u8` (`N = 2` current, `N - 1 = 1` accepted)
/// - `5`: `msg_type: u8` ([`TunnelMessageType`])
/// - `6..8`: `flags: u16` ([`TunnelFlags`])
/// - `8..10`: `job_id.shard: u16`
/// - `10..12`: `src_region_id: u16`
/// - `12..14`: `dst_region_id: u16`
/// - `14..16`: `reserved0: u16` (`0` in version >= 2)
/// - `16..24`: `job_id.sequence: u64`
/// - `24..32`: `network_id: u64`
/// - `32..40`: `epoch: u64` ([`PlacementEpoch`])
/// - `40..44`: `payload_len: u32` (inner payload byte length, `<= MAX_TUNNEL_PAYLOAD_LEN`)
/// - `44..48`: `reserved1: u32` (`0` in version >= 2)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TunnelHeader {
    pub version: u8,
    pub msg_type: TunnelMessageType,
    pub flags: TunnelFlags,
    pub job_id: JobId,
    pub src_region_id: u16,
    pub dst_region_id: u16,
    pub network_id: u64,
    pub epoch: PlacementEpoch,
    pub payload_len: u32,
}

impl TunnelHeader {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = TUNNEL_HEADER_LEN;

    /// Construct a `Data` tunnel header at the current protocol version (`N = 2`).
    pub const fn data(
        job_id: JobId,
        network_id: u64,
        epoch: PlacementEpoch,
        src_region_id: u16,
        dst_region_id: u16,
        flags: TunnelFlags,
        payload_len: u32,
    ) -> Self {
        Self {
            version: TUNNEL_PROTOCOL_VERSION,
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

    /// Construct a `Moved` control tunnel header at the current protocol version (`N = 2`).
    pub const fn moved(
        job_id: JobId,
        network_id: u64,
        new_epoch: PlacementEpoch,
        src_region_id: u16,
        dst_region_id: u16,
    ) -> Self {
        Self {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::Moved,
            flags: TunnelFlags::NONE,
            job_id,
            src_region_id,
            dst_region_id,
            network_id,
            epoch: new_epoch,
            payload_len: MovedPayload::WIRE_LEN as u32,
        }
    }

    /// Construct an `UnknownSandbox` control tunnel header at the current protocol version (`N = 2`).
    pub const fn unknown_sandbox(
        job_id: JobId,
        network_id: u64,
        epoch: PlacementEpoch,
        src_region_id: u16,
        dst_region_id: u16,
    ) -> Self {
        Self {
            version: TUNNEL_PROTOCOL_VERSION,
            msg_type: TunnelMessageType::UnknownSandbox,
            flags: TunnelFlags::NONE,
            job_id,
            src_region_id,
            dst_region_id,
            network_id,
            epoch,
            payload_len: 0,
        }
    }

    /// Return the total expected wire datagram length in bytes for this header.
    #[inline]
    pub const fn encoded_datagram_len(&self) -> usize {
        let extra = if self.flags.contains(TunnelFlags::ENCRYPTED)
            || matches!(self.msg_type, TunnelMessageType::HairpinEncap)
        {
            AEAD_ENVELOPE_OVERHEAD
        } else if self.flags.contains(TunnelFlags::AUTHENTICATED) {
            HMAC_TRAILER_LEN
        } else {
            0
        };
        Self::WIRE_LEN + (self.payload_len as usize) + extra
    }

    /// Encode this header into a fixed 48-byte little-endian array.
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        if !is_supported_tunnel_version(self.version) {
            return Err(WireError::UnsupportedVersion(self.version as u16));
        }
        if (self.payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(WireError::FrameTooLarge {
                len: self.payload_len,
                max: MAX_TUNNEL_PAYLOAD_LEN as u32,
            });
        }
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..4].copy_from_slice(&TUNNEL_MAGIC);
        buf[4] = self.version;
        buf[5] = self.msg_type as u8;
        buf[6..8].copy_from_slice(&self.flags.0.to_le_bytes());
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
        if !is_supported_tunnel_version(version) {
            return Err(WireError::UnsupportedVersion(version as u16));
        }
        let msg_type = TunnelMessageType::from_u8(bytes[5])?;
        if version >= 2 && (bytes[14..16] != [0, 0] || bytes[44..48] != [0, 0, 0, 0]) {
            return Err(WireError::NonZeroReserved("tunnel_header.reserved"));
        }
        let flags = TunnelFlags(u16::from_le_bytes(bytes[6..8].try_into().unwrap()));
        let shard = u16::from_le_bytes(bytes[8..10].try_into().unwrap());
        let src_region_id = u16::from_le_bytes(bytes[10..12].try_into().unwrap());
        let dst_region_id = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
        let sequence = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let network_id = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let epoch = PlacementEpoch(u64::from_le_bytes(bytes[32..40].try_into().unwrap()));
        let payload_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        if (payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_TUNNEL_PAYLOAD_LEN as u32,
            });
        }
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

/// Edge relay prefix at datagram bytes 48..74 (little-endian key ID and sequence).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RelayEnvelopePrefix {
    pub key_id: u16,
    pub sender: [u8; 16],
    pub seq: u64,
}

impl RelayEnvelopePrefix {
    pub const WIRE_LEN: usize = AEAD_ENVELOPE_PREFIX_LEN;

    pub fn nonce(&self) -> [u8; 12] {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.seq.to_le_bytes());
        nonce
    }

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0; Self::WIRE_LEN];
        out[..2].copy_from_slice(&self.key_id.to_le_bytes());
        out[2..18].copy_from_slice(&self.sender);
        out[18..].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Self {
        Self {
            key_id: u16::from_le_bytes(bytes[..2].try_into().unwrap()),
            sender: bytes[2..18].try_into().unwrap(),
            seq: u64::from_le_bytes(bytes[18..26].try_into().unwrap()),
        }
    }
}

/// Fixed 40-byte payload for [`TunnelMessageType::Moved`] replies from a worker switch.
///
/// The moved sandbox's `job_id` and `network_id` are carried in the enclosing [`TunnelHeader`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MovedPayload {
    pub new_worker_id: WorkerId,
    pub new_epoch: PlacementEpoch,
    pub new_region_id: u16,
    pub new_worker_addr: SocketAddr,
}

impl MovedPayload {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = MOVED_PAYLOAD_LEN;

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
        if bytes.len() > Self::WIRE_LEN {
            return Err(WireError::TrailingBytes(bytes.len() - Self::WIRE_LEN));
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

/// Encode a complete unauthenticated `Data` tunnel datagram (`TunnelHeader || inner_packet`) into `out`.
pub fn encode_data_frame_into(
    header: &TunnelHeader,
    inner_packet: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_intra_region_frame_into(header, inner_packet, None, out)
}

/// Encode an intra-region tunnel datagram (`TunnelHeader || payload [|| hmac_sha256]`) into `out`.
///
/// When `intra_region_key` is `Some(key)`, sets [`TunnelFlags::AUTHENTICATED`] and appends
/// a 32-byte RFC 2104 HMAC-SHA256 tag over `TunnelHeader || payload`.
pub fn encode_intra_region_frame_into(
    header: &TunnelHeader,
    payload: &[u8],
    intra_region_key: Option<&[u8; 32]>,
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    if payload.len() > MAX_TUNNEL_PAYLOAD_LEN {
        return Err(WireError::FrameTooLarge {
            len: payload.len().min(u32::MAX as usize) as u32,
            max: MAX_TUNNEL_PAYLOAD_LEN as u32,
        });
    }
    let mut hdr = *header;
    hdr.payload_len = payload.len() as u32;
    hdr.flags = hdr.flags.without(TunnelFlags::ENCRYPTED);
    if intra_region_key.is_some() {
        hdr.flags = hdr.flags.union(TunnelFlags::AUTHENTICATED);
    } else {
        hdr.flags = hdr.flags.without(TunnelFlags::AUTHENTICATED);
    }
    let raw_hdr = hdr.encode()?;
    let trailer = if intra_region_key.is_some() {
        HMAC_TRAILER_LEN
    } else {
        0
    };
    out.clear();
    out.reserve(TunnelHeader::WIRE_LEN + payload.len() + trailer);
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(payload);
    if let Some(key) = intra_region_key {
        let mac = hmac_sha256_parts(key, &[&raw_hdr, payload]);
        out.extend_from_slice(&mac);
    }
    Ok(())
}

/// Errors returned when decoding or authenticating an intra-region worker-to-edge frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IntraRegionFrameError {
    Wire(WireError),
    ConflictingCryptoFlags,
    UnexpectedEncryptedFrame,
    MissingIntraRegionAuth,
    AuthenticationFailed,
}

impl From<WireError> for IntraRegionFrameError {
    fn from(e: WireError) -> Self {
        Self::Wire(e)
    }
}

/// Decode and (when `intra_region_key` is configured) HMAC-SHA256-verify an intra-region
/// worker/edge tunnel datagram, returning `(header, payload_slice)` with zero heap allocation.
pub fn decode_intra_region_frame<'a>(
    frame: &'a [u8],
    intra_region_key: Option<&[u8; 32]>,
) -> Result<(TunnelHeader, &'a [u8]), IntraRegionFrameError> {
    let hdr = TunnelHeader::decode(frame)?;
    let has_encrypted = hdr.flags.contains(TunnelFlags::ENCRYPTED);
    let has_authenticated = hdr.flags.contains(TunnelFlags::AUTHENTICATED);
    if has_encrypted && has_authenticated {
        return Err(IntraRegionFrameError::ConflictingCryptoFlags);
    }
    if has_encrypted || hdr.msg_type == TunnelMessageType::HairpinEncap {
        return Err(IntraRegionFrameError::UnexpectedEncryptedFrame);
    }

    let payload_len = hdr.payload_len as usize;
    if has_authenticated || intra_region_key.is_some() {
        if !has_authenticated {
            return Err(IntraRegionFrameError::MissingIntraRegionAuth);
        }
        let Some(key) = intra_region_key else {
            return Err(IntraRegionFrameError::AuthenticationFailed);
        };
        let expected = TunnelHeader::WIRE_LEN + payload_len + HMAC_TRAILER_LEN;
        if frame.len() < expected {
            return Err(IntraRegionFrameError::Wire(WireError::BufferTooShort {
                expected,
                actual: frame.len(),
            }));
        }
        if frame.len() > expected {
            return Err(IntraRegionFrameError::Wire(WireError::TrailingBytes(
                frame.len() - expected,
            )));
        }
        let raw_hdr = &frame[..TunnelHeader::WIRE_LEN];
        let payload = &frame[TunnelHeader::WIRE_LEN..TunnelHeader::WIRE_LEN + payload_len];
        let tag: &[u8; HMAC_TRAILER_LEN] = frame[TunnelHeader::WIRE_LEN + payload_len..expected]
            .try_into()
            .unwrap();
        if !verify_hmac_sha256_parts(key, &[raw_hdr, payload], tag) {
            return Err(IntraRegionFrameError::AuthenticationFailed);
        }
        Ok((hdr, payload))
    } else {
        let expected = TunnelHeader::WIRE_LEN + payload_len;
        if frame.len() < expected {
            return Err(IntraRegionFrameError::Wire(WireError::BufferTooShort {
                expected,
                actual: frame.len(),
            }));
        }
        if frame.len() > expected {
            return Err(IntraRegionFrameError::Wire(WireError::TrailingBytes(
                frame.len() - expected,
            )));
        }
        Ok((hdr, &frame[TunnelHeader::WIRE_LEN..expected]))
    }
}

/// Encode a complete unauthenticated `Moved` control frame (`TunnelHeader || MovedPayload`).
pub fn encode_moved_frame(
    job_id: JobId,
    network_id: u64,
    src_region_id: u16,
    dst_region_id: u16,
    moved: &MovedPayload,
) -> Result<[u8; TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN], WireError> {
    let hdr = TunnelHeader::moved(
        job_id,
        network_id,
        moved.new_epoch,
        src_region_id,
        dst_region_id,
    );
    let mut out = [0u8; TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN];
    out[..TunnelHeader::WIRE_LEN].copy_from_slice(&hdr.encode()?);
    out[TunnelHeader::WIRE_LEN..].copy_from_slice(&moved.encode());
    Ok(out)
}

/// Encode a complete unauthenticated `UnknownSandbox` control frame.
pub fn encode_unknown_sandbox_frame(
    job_id: JobId,
    network_id: u64,
    epoch: PlacementEpoch,
    src_region_id: u16,
    dst_region_id: u16,
) -> Result<[u8; TunnelHeader::WIRE_LEN], WireError> {
    let hdr =
        TunnelHeader::unknown_sandbox(job_id, network_id, epoch, src_region_id, dst_region_id);
    hdr.encode()
}

/// Errors when sealing or opening an L10 cross-region hairpin frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HairpinError {
    Wire(WireError),
    Crypto(CryptoError),
    WrongMessageType,
    MissingEncryptedFlag,
    ConflictingCryptoFlags,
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

/// Seal an inner IP packet into a canonical L10 authenticated & encrypted `HairpinEncap` UDP frame.
///
/// The header and relay prefix (74 bytes) are the AAD. Each sequence must be unique
/// under the sender subkey. The nonce is four zero bytes followed by the sequence in LE.
pub fn seal_hairpin_frame(
    header: &TunnelHeader,
    key: &RelaySubkey,
    prefix: RelayEnvelopePrefix,
    plaintext: &[u8],
) -> Result<Vec<u8>, HairpinError> {
    if plaintext.len() > MAX_TUNNEL_PAYLOAD_LEN {
        return Err(HairpinError::Wire(WireError::FrameTooLarge {
            len: plaintext.len().min(u32::MAX as usize) as u32,
            max: MAX_TUNNEL_PAYLOAD_LEN as u32,
        }));
    }
    let mut hdr = *header;
    hdr.msg_type = TunnelMessageType::HairpinEncap;
    hdr.flags = hdr
        .flags
        .without(TunnelFlags::AUTHENTICATED)
        .union(TunnelFlags::ENCRYPTED);
    hdr.payload_len = plaintext.len() as u32;
    let raw_hdr = hdr.encode()?;

    let raw_prefix = prefix.encode();
    let nonce = prefix.nonce();

    let aad_len = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
    let mut out = Vec::with_capacity(aad_len + plaintext.len() + AEAD_TAG_LEN);
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(&raw_prefix);
    out.extend_from_slice(plaintext);

    let (aad, ct) = out.split_at_mut(aad_len);
    let tag = aead_seal_in_place(&key.0, &nonce, aad, ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Parsed metadata from an unopened `HairpinEncap` frame (before decrypting).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HairpinEnvelopeMeta {
    pub header: TunnelHeader,
    pub key_id: u16,
    pub sender: [u8; 16],
    pub seq: u64,
}

impl HairpinEnvelopeMeta {
    /// Return the decoded [`RelayEnvelopePrefix`].
    #[inline]
    pub const fn prefix(&self) -> RelayEnvelopePrefix {
        RelayEnvelopePrefix {
            key_id: self.key_id,
            sender: self.sender,
            seq: self.seq,
        }
    }
}

/// Inspect the unencrypted 74-byte AAD prefix of a `HairpinEncap` frame so the receiver can
/// select the peer region's key and check the replay window before decrypting.
pub fn peek_hairpin_meta(frame: &[u8]) -> Result<HairpinEnvelopeMeta, HairpinError> {
    let header = TunnelHeader::decode(frame)?;
    if header.msg_type != TunnelMessageType::HairpinEncap {
        return Err(HairpinError::WrongMessageType);
    }
    if header.flags.contains(TunnelFlags::AUTHENTICATED) {
        return Err(HairpinError::ConflictingCryptoFlags);
    }
    if !header.flags.contains(TunnelFlags::ENCRYPTED) {
        return Err(HairpinError::MissingEncryptedFlag);
    }
    let aad_len = TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN;
    let expected_total = header.encoded_datagram_len();
    if frame.len() < expected_total {
        return Err(HairpinError::Wire(WireError::BufferTooShort {
            expected: expected_total,
            actual: frame.len(),
        }));
    }
    if frame.len() > expected_total {
        return Err(HairpinError::Wire(WireError::TrailingBytes(
            frame.len() - expected_total,
        )));
    }
    let prefix = RelayEnvelopePrefix::decode(&frame[TunnelHeader::WIRE_LEN..aad_len]);
    Ok(HairpinEnvelopeMeta {
        header,
        key_id: prefix.key_id,
        sender: prefix.sender,
        seq: prefix.seq,
    })
}

/// Authenticate and decrypt an L10 `HairpinEncap` frame, returning `(meta, plaintext)`.
pub fn open_hairpin_frame(
    frame: &[u8],
    key: &RelaySubkey,
) -> Result<(HairpinEnvelopeMeta, Vec<u8>), HairpinError> {
    let meta = peek_hairpin_meta(frame)?;
    Ok((meta, open_relay_payload(frame, &meta, key)?))
}

// The caller has validated the frame length and header with peek_hairpin_meta.
pub(crate) fn open_relay_payload(
    frame: &[u8],
    meta: &HairpinEnvelopeMeta,
    key: &RelaySubkey,
) -> Result<Vec<u8>, CryptoError> {
    let (aad, body) = frame.split_at(TunnelHeader::WIRE_LEN + RelayEnvelopePrefix::WIRE_LEN);
    let nonce = meta.prefix().nonce();
    let mut buf = body.to_vec();
    let plaintext_len = aead_open_in_place_appended(&key.0, &nonce, aad, &mut buf)?;
    debug_assert_eq!(plaintext_len, meta.header.payload_len as usize);
    buf.truncate(plaintext_len);
    Ok(buf)
}

#[cfg(test)]
#[path = "tunnel_test.rs"]
mod tests;
