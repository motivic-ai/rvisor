//! Canonical fixed-layout binary UDP tunnel wire protocol (`"RVTN"`) shared
//! bit-for-bit between `rvisor-infra-edge`, `rvisor-worker-switch`, and
//! cross-region peer edges (L10).
//!
//! Wire layout (`N = 2` current, `N - 1 = 1` accepted, little-endian,
//! naturally aligned, zero implicit padding):
//! - Fixed 48-byte [`TunnelHeader`] (`0..48`)
//! - Optional 40-byte [`MovedPayload`] for [`TunnelMessageType::Moved`]
//! - Empty payload for [`TunnelMessageType::UnknownSandbox`]
//! - Optional 32-byte intra-region HMAC-SHA256 trailer when [`TunnelFlags::AUTHENTICATED`] is set
//! - Optional 16-byte [`AeadEnvelopePrefix`] (`48..64`) + ciphertext + 16-byte Poly1305 tag
//!   when [`TunnelFlags::ENCRYPTED`] / [`TunnelMessageType::HairpinEncap`] is set, using
//!   the 64-byte `TunnelHeader || AeadEnvelopePrefix` prefix as RFC 8439 AAD and bytes
//!   `52..64` (`nonce_salt || seq`) as the 96-bit nonce.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rvisor_protocol::{JobId, PlacementEpoch, WireError, WorkerId};

use crate::crypto::{
    CryptoError, aead_open_in_place, aead_seal_in_place, hmac_sha256_parts,
    verify_hmac_sha256_parts,
};

/// Magic bytes identifying an rvisor dataplane UDP tunnel frame (`"RVTN"`).
pub const TUNNEL_MAGIC: [u8; 4] = *b"RVTN";

/// Current dataplane tunnel header version (`N = 2`).
pub const TUNNEL_PROTOCOL_VERSION: u8 = 2;

/// Oldest dataplane tunnel header version accepted (`N - 1 = 1`).
pub const MIN_TUNNEL_PROTOCOL_VERSION: u8 = 1;

/// Convenience alias for [`TUNNEL_PROTOCOL_VERSION`].
pub const TUNNEL_VERSION: u8 = TUNNEL_PROTOCOL_VERSION;

/// Maximum inner payload bytes carried in a single tunnel UDP datagram.
pub const MAX_TUNNEL_PAYLOAD_LEN: usize = 65_000;

/// Fixed wire size of [`AeadEnvelopePrefix`] (`key_id: 2 + reserved: 2 + nonce_salt: 4 + seq: 8`).
pub const AEAD_ENVELOPE_PREFIX_LEN: usize = 16;

/// Size of an RFC 8439 Poly1305 authentication tag in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// Total wire overhead of an encrypted AEAD envelope beyond the 48-byte `TunnelHeader`:
/// `AeadEnvelopePrefix (16 B) + Poly1305 tag (16 B) = 32 B`.
pub const AEAD_ENVELOPE_OVERHEAD: usize = AEAD_ENVELOPE_PREFIX_LEN + AEAD_TAG_LEN;

/// Convenience alias for [`AEAD_ENVELOPE_OVERHEAD`].
pub const HAIRPIN_AEAD_OVERHEAD: usize = AEAD_ENVELOPE_OVERHEAD;

/// Wire size of the intra-region HMAC-SHA256 authentication trailer.
pub const HMAC_TRAILER_LEN: usize = 32;

/// Returns `true` if `version` is within `[N - 1, N]` (`1..=2`).
#[inline]
pub const fn is_supported_tunnel_version(version: u8) -> bool {
    version >= MIN_TUNNEL_PROTOCOL_VERSION && version <= TUNNEL_PROTOCOL_VERSION
}

/// Negotiate the highest mutually supported tunnel protocol version between two endpoints.
#[inline]
pub const fn negotiate_tunnel_version(
    local_min: u8,
    local_max: u8,
    peer_min: u8,
    peer_max: u8,
) -> Option<u8> {
    let low = if local_min > peer_min {
        local_min
    } else {
        peer_min
    };
    let high = if local_max < peer_max {
        local_max
    } else {
        peer_max
    };
    if low <= high { Some(high) } else { None }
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
    pub const DEDICATED_INGRESS: Self = Self(1 << 0);
    /// Packet is an egress port-block return packet (edge -> switch).
    pub const EGRESS_RETURN: Self = Self(1 << 1);
    /// Packet is routed to the warden's dedicated control-plane prefix (`fd00:7276:0001::/48`).
    pub const CONTROL_ENDPOINT: Self = Self(1 << 2);
    /// L10 hairpin relay: return traffic from origin region to remote worker region.
    pub const HAIRPIN_RETURN: Self = Self(1 << 3);
    /// L10 hairpin relay: outbound reply from remote worker region back to origin region.
    pub const HAIRPIN_OUTBOUND: Self = Self(1 << 4);
    /// Outbound internet egress packet (switch -> edge).
    pub const EGRESS_OUTBOUND: Self = Self(1 << 5);
    /// Payload is encrypted & authenticated with RFC 8439 ChaCha20-Poly1305 AEAD.
    pub const ENCRYPTED: Self = Self(1 << 6);
    /// Header + payload are authenticated with a 32-byte intra-region HMAC-SHA256 trailer.
    pub const AUTHENTICATED: Self = Self(1 << 7);
    /// Edge-initiated ingress packet (edge -> switch) or its reply (switch -> edge).
    pub const EDGE_INGRESS: Self = Self(1 << 8);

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

/// Packet came from or goes to a dedicated public address (`1 << 0`).
pub const TUNNEL_FLAG_DEDICATED_IP: u16 = TunnelFlags::DEDICATED_INGRESS.0;
/// Packet is an egress port-block return packet (`1 << 1`).
pub const TUNNEL_FLAG_EGRESS_RETURN: u16 = TunnelFlags::EGRESS_RETURN.0;
/// Packet is routed to the warden's dedicated control-plane prefix (`1 << 2`).
pub const TUNNEL_FLAG_CONTROL_PLANE: u16 = TunnelFlags::CONTROL_ENDPOINT.0;
/// L10 hairpin relay: return traffic from origin region to remote worker region (`1 << 3`).
pub const TUNNEL_FLAG_HAIRPIN_RETURN: u16 = TunnelFlags::HAIRPIN_RETURN.0;
/// L10 hairpin relay: outbound reply from remote worker region back to origin region (`1 << 4`).
pub const TUNNEL_FLAG_HAIRPIN_OUTBOUND: u16 = TunnelFlags::HAIRPIN_OUTBOUND.0;
/// Outbound internet egress packet (`1 << 5`).
pub const TUNNEL_FLAG_EGRESS_OUTBOUND: u16 = TunnelFlags::EGRESS_OUTBOUND.0;
/// Payload is protected by the canonical ChaCha20-Poly1305 AEAD envelope (`1 << 6`).
pub const TUNNEL_FLAG_ENCRYPTED: u16 = TunnelFlags::ENCRYPTED.0;
/// Header + payload carry a 32-byte intra-region HMAC-SHA256 trailer (`1 << 7`).
pub const TUNNEL_FLAG_AUTHENTICATED: u16 = TunnelFlags::AUTHENTICATED.0;
/// Edge-initiated ingress packet or its reply (`1 << 8`).
pub const TUNNEL_FLAG_EDGE_INGRESS: u16 = TunnelFlags::EDGE_INGRESS.0;

/// Discriminant for canonical UDP tunnel frames (`TunnelHeader` byte 5).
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
    /// Decode a wire discriminant byte into a [`TunnelMessageType`].
    #[inline]
    pub const fn from_u8(v: u8) -> Result<Self, WireError> {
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
    pub const WIRE_LEN: usize = 48;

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

/// Fixed 16-byte AEAD envelope prefix immediately following [`TunnelHeader`]
/// whenever [`TunnelFlags::ENCRYPTED`] or [`TunnelMessageType::HairpinEncap`] is set.
///
/// Wire layout (datagram bytes `48..64`, naturally aligned, zero implicit padding):
/// - `0..2` (`48..50`): `key_id: u16` (LE)
/// - `2..4` (`50..52`): `reserved: u16` (LE, `0` in version >= 2)
/// - `4..8` (`52..56`): `nonce_salt: u32` (LE)
/// - `8..16` (`56..64`): `seq: u64` (LE)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AeadEnvelopePrefix {
    pub key_id: u16,
    pub nonce_salt: u32,
    pub seq: u64,
}

impl AeadEnvelopePrefix {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = AEAD_ENVELOPE_PREFIX_LEN;

    /// Derive the 12-byte RFC 8439 ChaCha20-Poly1305 nonce (`nonce_salt LE || seq LE`).
    #[inline]
    pub const fn nonce(&self) -> [u8; 12] {
        let s = self.nonce_salt.to_le_bytes();
        let q = self.seq.to_le_bytes();
        [
            s[0], s[1], s[2], s[3], q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7],
        ]
    }

    /// Encode into 16 little-endian bytes.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..2].copy_from_slice(&self.key_id.to_le_bytes());
        // 2..4 reserved = 0
        out[4..8].copy_from_slice(&self.nonce_salt.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    /// Decode from 16 little-endian bytes, enforcing zero reserved bytes for `version >= 2`.
    pub fn decode(bytes: &[u8], version: u8) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if version >= 2 && bytes[2..4] != [0, 0] {
            return Err(WireError::NonZeroReserved("aead_envelope.reserved"));
        }
        let key_id = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let nonce_salt = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let seq = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        Ok(Self {
            key_id,
            nonce_salt,
            seq,
        })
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
/// Layout: `TunnelHeader (48B) || AeadEnvelopePrefix (16B) || ciphertext (N) || Poly1305 tag (16B)`.
/// The 64-byte prefix (`TunnelHeader || AeadEnvelopePrefix`) is authenticated as RFC 8439 AEAD AAD,
/// and bytes `52..64` (`nonce_salt || seq`) form the 96-bit nonce. The caller owns nonce
/// uniqueness: `prefix` must never repeat under `key`.
pub fn seal_hairpin_frame(
    header: &TunnelHeader,
    key: &[u8; 32],
    prefix: AeadEnvelopePrefix,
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

    let aad_len = TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN;
    let mut out = Vec::with_capacity(aad_len + plaintext.len() + AEAD_TAG_LEN);
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(&raw_prefix);
    out.extend_from_slice(plaintext);

    let (aad, ct) = out.split_at_mut(aad_len);
    let tag = aead_seal_in_place(key, &nonce, aad, ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Parsed metadata from an unopened `HairpinEncap` frame (before decrypting).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HairpinEnvelopeMeta {
    pub header: TunnelHeader,
    pub key_id: u16,
    pub nonce_salt: u32,
    pub seq: u64,
}

impl HairpinEnvelopeMeta {
    /// Return the decoded [`AeadEnvelopePrefix`].
    #[inline]
    pub const fn prefix(&self) -> AeadEnvelopePrefix {
        AeadEnvelopePrefix {
            key_id: self.key_id,
            nonce_salt: self.nonce_salt,
            seq: self.seq,
        }
    }
}

/// Inspect the unencrypted 64-byte AAD prefix of a `HairpinEncap` frame so the receiver can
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
    let aad_len = TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN;
    let expected_total = aad_len + (header.payload_len as usize) + AEAD_TAG_LEN;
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
    let prefix =
        AeadEnvelopePrefix::decode(&frame[TunnelHeader::WIRE_LEN..aad_len], header.version)?;
    Ok(HairpinEnvelopeMeta {
        header,
        key_id: prefix.key_id,
        nonce_salt: prefix.nonce_salt,
        seq: prefix.seq,
    })
}

/// Authenticate and decrypt an L10 `HairpinEncap` frame, returning `(meta, plaintext)`.
pub fn open_hairpin_frame(
    frame: &[u8],
    key: &[u8; 32],
) -> Result<(HairpinEnvelopeMeta, Vec<u8>), HairpinError> {
    let meta = peek_hairpin_meta(frame)?;
    let aad_len = TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN;
    let plaintext_len = meta.header.payload_len as usize;
    let tag_start = aad_len + plaintext_len;
    let total_len = tag_start + AEAD_TAG_LEN;

    let aad = &frame[..aad_len];
    let mut plaintext = frame[aad_len..tag_start].to_vec();
    let tag: [u8; AEAD_TAG_LEN] = frame[tag_start..total_len].try_into().unwrap();
    let nonce = meta.prefix().nonce();

    aead_open_in_place(key, &nonce, aad, &mut plaintext, &tag)?;
    Ok((meta, plaintext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_header_v1_v2_and_moved_roundtrip() {
        assert_eq!(negotiate_tunnel_version(1, 2, 1, 1), Some(1));
        assert_eq!(negotiate_tunnel_version(1, 2, 1, 2), Some(2));
        assert_eq!(negotiate_tunnel_version(2, 2, 1, 1), None);

        let hdr = TunnelHeader::data(
            JobId::new(7, 42),
            999,
            PlacementEpoch(12),
            1,
            2,
            TunnelFlags::EGRESS_RETURN,
            128,
        );
        let raw = hdr.encode().unwrap();
        assert_eq!(raw.len(), 48);
        assert_eq!(TunnelHeader::decode(&raw).unwrap(), hdr);

        // N - 1 (version 1) round-trip
        let mut hdr_v1 = hdr;
        hdr_v1.version = MIN_TUNNEL_PROTOCOL_VERSION;
        let raw_v1 = hdr_v1.encode().unwrap();
        assert_eq!(TunnelHeader::decode(&raw_v1).unwrap(), hdr_v1);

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
    fn intra_region_hmac_roundtrip_and_tamper_rejection() {
        let key = [0x99u8; 32];
        let hdr = TunnelHeader::data(
            JobId::new(2, 10),
            77,
            PlacementEpoch(4),
            1,
            1,
            TunnelFlags::EGRESS_RETURN,
            0,
        );
        let payload = b"intra-region-authenticated-ip-packet";
        let mut out = Vec::new();
        encode_intra_region_frame_into(&hdr, payload, Some(&key), &mut out).unwrap();
        assert_eq!(
            out.len(),
            TunnelHeader::WIRE_LEN + payload.len() + HMAC_TRAILER_LEN
        );

        let (dec_hdr, dec_body) = decode_intra_region_frame(&out, Some(&key)).unwrap();
        assert!(dec_hdr.flags.contains(TunnelFlags::AUTHENTICATED));
        assert_eq!(dec_body, payload);

        // Flip 1 header bit -> HMAC failure
        let mut bad_hdr = out.clone();
        bad_hdr[24] ^= 0x01;
        assert_eq!(
            decode_intra_region_frame(&bad_hdr, Some(&key)),
            Err(IntraRegionFrameError::AuthenticationFailed)
        );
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
            TunnelFlags::HAIRPIN_RETURN,
            0,
        );
        let payload = b"raw-ipv4-packet-payload-bytes";
        let mut sealed = seal_hairpin_frame(
            &hdr,
            &key,
            AeadEnvelopePrefix {
                key_id: 9,
                nonce_salt: 0xA1B2_C3D4,
                seq: 12345,
            },
            payload,
        )
        .unwrap();
        assert_eq!(
            sealed.len(),
            TunnelHeader::WIRE_LEN + AEAD_ENVELOPE_OVERHEAD + payload.len()
        );

        let (meta, opened) = open_hairpin_frame(&sealed, &key).unwrap();
        assert_eq!(meta.header.job_id, JobId::new(3, 1001));
        assert!(meta.header.flags.contains(TunnelFlags::ENCRYPTED));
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
