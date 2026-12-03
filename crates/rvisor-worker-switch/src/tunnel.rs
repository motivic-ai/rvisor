//! Canonical binary UDP tunnel wire protocol (`"RVTN"`) shared bit-for-bit
//! between `rvisor-worker-switch` and `rvisor-infra-edge`, including:
//! - Fixed 48-byte little-endian [`TunnelHeader`] (`N = 2` / `N - 1 = 1` negotiable)
//! - Fixed 40-byte [`MovedPayload`] for live-migration cutover notifications
//! - `UnknownSandbox` control frames
//! - Intra-region HMAC-SHA256 authentication trailer (32 bytes)
//! - Inter-region RFC 8439 ChaCha20-Poly1305 AEAD envelope (16-byte [`AeadEnvelopePrefix`]
//!   + ciphertext + 16-byte Poly1305 tag, with 64-byte header+prefix AAD)
//! - Non-blocking UDP socket transport ([`TunnelTransport`], [`UdpTunnelTransport`])

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ring::rand::{SecureRandom, SystemRandom};
use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};
use socket2::SockRef;

use crate::crypto::{
    AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN, SHA256_LEN, aead_open_in_place, aead_seal_in_place,
    hmac_sha256_parts, verify_hmac_sha256_parts,
};

/// Wire magic bytes for a [`TunnelHeader`] (`"RVTN"`).
pub const TUNNEL_MAGIC: [u8; 4] = *b"RVTN";

/// Current UDP tunnel protocol version (`N = 2`).
pub const TUNNEL_PROTOCOL_VERSION: u8 = 2;

/// Oldest UDP tunnel protocol version accepted (`N - 1 = 1`).
pub const MIN_TUNNEL_PROTOCOL_VERSION: u8 = 1;

/// Maximum inner payload bytes carried in a single tunnel UDP datagram.
pub const MAX_TUNNEL_PAYLOAD_LEN: usize = 65_000;

/// Fixed wire size of [`AeadEnvelopePrefix`] (`key_id: 2 + reserved: 2 + nonce_salt: 4 + seq: 8`).
pub const AEAD_ENVELOPE_PREFIX_LEN: usize = 16;

/// Total wire overhead added by an encrypted AEAD envelope beyond [`TunnelHeader::WIRE_LEN`]:
/// `AeadEnvelopePrefix (16 B) + Poly1305 tag (16 B) = 32 B`.
pub const AEAD_ENVELOPE_OVERHEAD: usize = AEAD_ENVELOPE_PREFIX_LEN + AEAD_TAG_LEN;

/// Wire size of the intra-region HMAC-SHA256 authentication trailer.
pub const HMAC_TRAILER_LEN: usize = SHA256_LEN;

/// Default `SO_RCVBUF` / `SO_SNDBUF` size requested on UDP tunnel sockets (`4 MiB`).
///
/// Linux's default `net.core.rmem_default` (`~212 KiB`) overflows under multi-megabyte
/// autotuned TCP bursts (`TcpConfig::default()` scales up to `4 MiB`), causing silent
/// kernel UDP datagram drops (`Udp: RcvbufErrors`) and TCP retransmission storms.
pub const DEFAULT_UDP_SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;

/// Most datagrams [`TunnelTransport::send_segments`] is handed at once (Linux's
/// `UDP_MAX_SEGMENTS` before it was raised).
pub const MAX_GSO_SEGMENTS: usize = 64;

/// Most bytes [`TunnelTransport::send_segments`] is handed at once: the UDP payload limit of
/// one IPv4 datagram, which one `UDP_SEGMENT` send may not exceed.
pub const MAX_GSO_BYTES: usize = 65_507;

/// Discriminant for canonical UDP tunnel frames (`TunnelHeader` byte 5).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TunnelMessageType {
    /// Encapsulated inner IPv4/IPv6 packet between worker switches or edge and switch.
    Data = 0,
    /// Control notification announcing that a sandbox moved to a newer `(worker, epoch)`.
    Moved = 1,
    /// Control notification announcing that the sandbox is not hosted on the target worker.
    UnknownSandbox = 2,
    /// L10 authenticated & encrypted cross-region hairpin relay frame.
    HairpinEncap = 3,
}

impl TunnelMessageType {
    /// Decode a wire discriminant byte into a [`TunnelMessageType`].
    #[inline]
    pub const fn from_u8(v: u8) -> Result<Self, TunnelError> {
        match v {
            0 => Ok(Self::Data),
            1 => Ok(Self::Moved),
            2 => Ok(Self::UnknownSandbox),
            3 => Ok(Self::HairpinEncap),
            other => Err(TunnelError::InvalidMessageType(other)),
        }
    }
}

/// Canonical bitflags carried in [`TunnelHeader::flags`] (bytes `6..8`).
///
/// Bit positions are identical across `rvisor-worker-switch` and `rvisor-infra-edge`:
/// - bit 0 (`0x0001`): `DEDICATED_INGRESS`
/// - bit 1 (`0x0002`): `EGRESS_RETURN`
/// - bit 2 (`0x0004`): `CONTROL_ENDPOINT`
/// - bit 3 (`0x0008`): `HAIRPIN_RETURN`
/// - bit 4 (`0x0010`): `HAIRPIN_OUTBOUND`
/// - bit 5 (`0x0020`): `EGRESS_OUTBOUND`
/// - bit 6 (`0x0040`): `ENCRYPTED`
/// - bit 7 (`0x0080`): `AUTHENTICATED`
/// - bit 8 (`0x0100`): `EDGE_INGRESS`
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct TunnelFlags(pub u16);

impl TunnelFlags {
    /// No optional flags set (standard sandbox-to-sandbox `Data` or unflagged control frame).
    pub const NONE: Self = Self(0);
    /// Traffic arriving on or replying via a dedicated public IP.
    pub const DEDICATED_INGRESS: Self = Self(1 << 0);
    /// Return internet egress packet (edge -> switch via shared egress port block).
    pub const EGRESS_RETURN: Self = Self(1 << 1);
    /// Authenticated edge-to-sandbox control-endpoint packet (exec/PTY, `/48` control prefix).
    pub const CONTROL_ENDPOINT: Self = Self(1 << 2);
    /// L10 hairpin relay: return traffic from origin region to remote worker region.
    pub const HAIRPIN_RETURN: Self = Self(1 << 3);
    /// L10 hairpin relay: outbound reply from remote worker region back to origin region.
    pub const HAIRPIN_OUTBOUND: Self = Self(1 << 4);
    /// Outbound internet egress packet (switch -> edge).
    pub const EGRESS_OUTBOUND: Self = Self(1 << 5);
    /// Payload is encrypted & authenticated with RFC 8439 ChaCha20-Poly1305
    /// (`AeadEnvelopePrefix (16B) || ciphertext || Poly1305 tag (16B)`).
    pub const ENCRYPTED: Self = Self(1 << 6);
    /// Header + payload are authenticated with an appended 32-byte HMAC-SHA256 tag
    /// using the intra-region `tunnel_key`.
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

/// Errors encountered when encoding, decoding, authenticating, or sending tunnel packets.
#[derive(Debug)]
pub enum TunnelError {
    BufferTooShort { expected: usize, actual: usize },
    InvalidMagic([u8; 4]),
    UnsupportedVersion(u8),
    InvalidMessageType(u8),
    NonZeroReserved,
    PayloadTooLarge(usize),
    LengthMismatch { expected: usize, actual: usize },
    ConflictingCryptoFlags,
    UnencryptedInterRegion,
    MissingIntraRegionAuth,
    AuthenticationFailed,
    InvalidMovedPayload,
    Io(io::Error),
}

impl core::fmt::Display for TunnelError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BufferTooShort { expected, actual } => {
                write!(
                    f,
                    "tunnel datagram too short: expected >= {expected}, got {actual}"
                )
            }
            Self::InvalidMagic(m) => write!(f, "invalid tunnel magic: {m:?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported tunnel version: {v}"),
            Self::InvalidMessageType(t) => write!(f, "invalid tunnel message type: {t}"),
            Self::NonZeroReserved => write!(f, "non-zero reserved bytes in tunnel header"),
            Self::PayloadTooLarge(n) => {
                write!(f, "tunnel payload {n} exceeds max {MAX_TUNNEL_PAYLOAD_LEN}")
            }
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "tunnel datagram length mismatch: expected {expected}, got {actual}"
                )
            }
            Self::ConflictingCryptoFlags => {
                write!(
                    f,
                    "tunnel packet sets both ENCRYPTED and AUTHENTICATED flags"
                )
            }
            Self::UnencryptedInterRegion => {
                write!(f, "inter-region tunnel packet must be encrypted")
            }
            Self::MissingIntraRegionAuth => {
                write!(f, "intra-region tunnel packet missing required MAC")
            }
            Self::AuthenticationFailed => write!(f, "tunnel packet authentication failed"),
            Self::InvalidMovedPayload => write!(f, "malformed Moved control payload"),
            Self::Io(e) => write!(f, "tunnel I/O error: {e}"),
        }
    }
}

impl std::error::Error for TunnelError {}

impl From<io::Error> for TunnelError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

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

/// Fixed 48-byte canonical binary header for all cross-worker and worker-to-edge UDP tunnels.
///
/// Layout (little-endian, naturally aligned, zero implicit padding):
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
    /// Fixed binary size in bytes.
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
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], TunnelError> {
        if !is_supported_tunnel_version(self.version) {
            return Err(TunnelError::UnsupportedVersion(self.version));
        }
        if (self.payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(TunnelError::PayloadTooLarge(self.payload_len as usize));
        }
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&TUNNEL_MAGIC);
        out[4] = self.version;
        out[5] = self.msg_type as u8;
        out[6..8].copy_from_slice(&self.flags.0.to_le_bytes());
        out[8..10].copy_from_slice(&self.job_id.shard.to_le_bytes());
        out[10..12].copy_from_slice(&self.src_region_id.to_le_bytes());
        out[12..14].copy_from_slice(&self.dst_region_id.to_le_bytes());
        // 14..16 reserved0 = 0
        out[16..24].copy_from_slice(&self.job_id.sequence.to_le_bytes());
        out[24..32].copy_from_slice(&self.network_id.to_le_bytes());
        out[32..40].copy_from_slice(&self.epoch.0.to_le_bytes());
        out[40..44].copy_from_slice(&self.payload_len.to_le_bytes());
        // 44..48 reserved1 = 0
        Ok(out)
    }

    /// Decode a header from its fixed 48-byte little-endian wire representation.
    pub fn decode(buf: &[u8]) -> Result<Self, TunnelError> {
        if buf.len() < Self::WIRE_LEN {
            return Err(TunnelError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: buf.len(),
            });
        }
        let magic: [u8; 4] = buf[0..4].try_into().unwrap();
        if magic != TUNNEL_MAGIC {
            return Err(TunnelError::InvalidMagic(magic));
        }
        let version = buf[4];
        if !is_supported_tunnel_version(version) {
            return Err(TunnelError::UnsupportedVersion(version));
        }
        let msg_type = TunnelMessageType::from_u8(buf[5])?;
        if version >= 2 && (buf[14..16] != [0, 0] || buf[44..48] != [0, 0, 0, 0]) {
            return Err(TunnelError::NonZeroReserved);
        }
        let flags = TunnelFlags(u16::from_le_bytes([buf[6], buf[7]]));
        let shard = u16::from_le_bytes([buf[8], buf[9]]);
        let src_region_id = u16::from_le_bytes([buf[10], buf[11]]);
        let dst_region_id = u16::from_le_bytes([buf[12], buf[13]]);
        let sequence = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let network_id = u64::from_le_bytes(buf[24..32].try_into().unwrap());
        let epoch = PlacementEpoch(u64::from_le_bytes(buf[32..40].try_into().unwrap()));
        let payload_len = u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]);
        if (payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(TunnelError::PayloadTooLarge(payload_len as usize));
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
/// - `2..4` (`50..52`): `reserved: u16` (LE, must be `0` in version >= 2)
/// - `4..8` (`52..56`): `nonce_salt: u32` (LE)
/// - `8..16` (`56..64`): `seq: u64` (LE)
///
/// The exact 64-byte prefix `TunnelHeader (48B) || AeadEnvelopePrefix (16B)` is
/// authenticated as RFC 8439 ChaCha20-Poly1305 AAD, and datagram bytes `52..64`
/// (`nonce_salt || seq`) form the 96-bit AEAD nonce.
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
    pub const fn nonce(&self) -> [u8; AEAD_NONCE_LEN] {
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
    pub fn decode(buf: &[u8], version: u8) -> Result<Self, TunnelError> {
        if buf.len() < Self::WIRE_LEN {
            return Err(TunnelError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: buf.len(),
            });
        }
        if version >= 2 && buf[2..4] != [0, 0] {
            return Err(TunnelError::NonZeroReserved);
        }
        let key_id = u16::from_le_bytes([buf[0], buf[1]]);
        let nonce_salt = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let seq = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        Ok(Self {
            key_id,
            nonce_salt,
            seq,
        })
    }
}

/// Inter-region AEAD uses the region tunnel key directly. Same-region MACs and worker
/// policy tokens use subkeys derived from that key under separate labels.
#[derive(Clone, Debug)]
pub struct TunnelCrypto {
    /// 32-byte ChaCha20-Poly1305 key for authenticated & encrypted inter-region tunnels.
    pub inter_region_key: [u8; AEAD_KEY_LEN],
    /// Key rotation identifier stamped in [`AeadEnvelopePrefix::key_id`] (default `0`).
    pub inter_region_key_id: u16,
    /// Optional same-region HMAC-SHA256 key derived by [`crate::intra_region_mac_key`].
    pub intra_region_key: Option<[u8; AEAD_KEY_LEN]>,
}

/// Per-instance 96-bit AEAD nonce source: a random `nonce_salt` and a random starting `seq`
/// below `2^63`, so a restarted switch or another sender under the same key does not repeat a
/// nonce: two instances collide only if their salts match and their `seq` ranges overlap.
pub struct NonceGenerator {
    nonce_salt: u32,
    counter: AtomicU64,
}

impl NonceGenerator {
    /// Draw a fresh salt and starting `seq` from the system CSPRNG.
    pub fn new() -> Self {
        let mut r = [0u8; 12];
        SystemRandom::new()
            .fill(&mut r)
            .expect("system CSPRNG unavailable");
        Self {
            nonce_salt: u32::from_le_bytes(r[..4].try_into().unwrap()),
            counter: AtomicU64::new(u64::from_le_bytes(r[4..].try_into().unwrap()) >> 1),
        }
    }

    /// Allocate the next unique [`AeadEnvelopePrefix`] for `key_id`.
    #[inline]
    pub fn next_prefix(&self, key_id: u16) -> AeadEnvelopePrefix {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        AeadEnvelopePrefix {
            key_id,
            nonce_salt: self.nonce_salt,
            seq,
        }
    }

    /// Allocate the next unique 12-byte ChaCha20-Poly1305 nonce.
    #[inline]
    pub fn next(&self) -> [u8; AEAD_NONCE_LEN] {
        self.next_prefix(0).nonce()
    }
}

impl Default for NonceGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Encode and protect a canonical tunnel datagram according to its region pair and crypto settings.
///
/// - Whenever `header.src_region_id != header.dst_region_id`, `header.flags.contains(ENCRYPTED)`,
///   or `header.msg_type == HairpinEncap`, the payload is encrypted with ChaCha20-Poly1305 using
///   the canonical 64-byte AAD (`TunnelHeader || AeadEnvelopePrefix`) and a 16-byte Poly1305 tag
///   is appended.
/// - Otherwise, if `crypto.intra_region_key` is present, a 32-byte HMAC-SHA256 tag over
///   `TunnelHeader || payload` is appended and `TunnelFlags::AUTHENTICATED` is set.
/// - Otherwise, `TunnelHeader || payload` is emitted with zero extra overhead.
pub fn encode_tunnel_datagram(
    mut header: TunnelHeader,
    payload: &[u8],
    crypto: &TunnelCrypto,
    nonce_gen: &NonceGenerator,
) -> Result<Vec<u8>, TunnelError> {
    if payload.len() > MAX_TUNNEL_PAYLOAD_LEN {
        return Err(TunnelError::PayloadTooLarge(payload.len()));
    }
    header.payload_len = payload.len() as u32;

    let inter_region = header.src_region_id != header.dst_region_id;
    let encrypt = inter_region
        || header.flags.contains(TunnelFlags::ENCRYPTED)
        || header.msg_type == TunnelMessageType::HairpinEncap;

    if encrypt {
        header.flags = header
            .flags
            .without(TunnelFlags::AUTHENTICATED)
            .union(TunnelFlags::ENCRYPTED);
        let hdr_bytes = header.encode()?;
        let prefix = nonce_gen.next_prefix(crypto.inter_region_key_id);
        let prefix_bytes = prefix.encode();
        let nonce = prefix.nonce();

        let aad_len = TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN;
        let mut out = Vec::with_capacity(aad_len + payload.len() + AEAD_TAG_LEN);
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(&prefix_bytes);
        out.extend_from_slice(payload);

        let (aad, ct) = out.split_at_mut(aad_len);
        let tag = aead_seal_in_place(&crypto.inter_region_key, &nonce, aad, ct);
        out.extend_from_slice(&tag);
        Ok(out)
    } else if let Some(mac_key) = &crypto.intra_region_key {
        header.flags = header.flags.union(TunnelFlags::AUTHENTICATED);
        let hdr_bytes = header.encode()?;
        let mac = hmac_sha256_parts(mac_key, &[&hdr_bytes, payload]);
        let mut out = Vec::with_capacity(TunnelHeader::WIRE_LEN + payload.len() + HMAC_TRAILER_LEN);
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(payload);
        out.extend_from_slice(&mac);
        Ok(out)
    } else {
        if header.flags.contains(TunnelFlags::AUTHENTICATED) {
            return Err(TunnelError::MissingIntraRegionAuth);
        }
        let hdr_bytes = header.encode()?;
        let mut out = Vec::with_capacity(TunnelHeader::WIRE_LEN + payload.len());
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(payload);
        Ok(out)
    }
}

/// Decode, authenticate, and (if encrypted) decrypt a received canonical tunnel datagram.
pub fn decode_tunnel_datagram(
    datagram: &[u8],
    local_region_id: u16,
    crypto: &TunnelCrypto,
) -> Result<(TunnelHeader, Vec<u8>), TunnelError> {
    let header = TunnelHeader::decode(datagram)?;
    let payload_len = header.payload_len as usize;

    let has_encrypted = header.flags.contains(TunnelFlags::ENCRYPTED);
    let has_authenticated = header.flags.contains(TunnelFlags::AUTHENTICATED);
    if has_encrypted && has_authenticated {
        return Err(TunnelError::ConflictingCryptoFlags);
    }

    let inter_region =
        header.src_region_id != local_region_id || header.src_region_id != header.dst_region_id;
    let requires_aead = inter_region || header.msg_type == TunnelMessageType::HairpinEncap;
    if requires_aead && !has_encrypted {
        return Err(TunnelError::UnencryptedInterRegion);
    }

    if has_encrypted {
        let aad_len = TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN;
        let expected = aad_len + payload_len + AEAD_TAG_LEN;
        if datagram.len() != expected {
            return Err(TunnelError::LengthMismatch {
                expected,
                actual: datagram.len(),
            });
        }
        let prefix =
            AeadEnvelopePrefix::decode(&datagram[TunnelHeader::WIRE_LEN..aad_len], header.version)?;
        if prefix.key_id != crypto.inter_region_key_id {
            return Err(TunnelError::AuthenticationFailed);
        }
        let aad = &datagram[..aad_len];
        let mut payload = datagram[aad_len..aad_len + payload_len].to_vec();
        let tag: [u8; AEAD_TAG_LEN] = datagram[aad_len + payload_len..expected]
            .try_into()
            .unwrap();
        let nonce = prefix.nonce();
        aead_open_in_place(&crypto.inter_region_key, &nonce, aad, &mut payload, &tag)
            .map_err(|_| TunnelError::AuthenticationFailed)?;
        Ok((header, payload))
    } else if has_authenticated || crypto.intra_region_key.is_some() {
        if !has_authenticated {
            return Err(TunnelError::MissingIntraRegionAuth);
        }
        let Some(mac_key) = &crypto.intra_region_key else {
            return Err(TunnelError::AuthenticationFailed);
        };
        let expected = TunnelHeader::WIRE_LEN + payload_len + HMAC_TRAILER_LEN;
        if datagram.len() != expected {
            return Err(TunnelError::LengthMismatch {
                expected,
                actual: datagram.len(),
            });
        }
        let hdr_bytes = &datagram[..TunnelHeader::WIRE_LEN];
        let payload = &datagram[TunnelHeader::WIRE_LEN..TunnelHeader::WIRE_LEN + payload_len];
        let tag: [u8; HMAC_TRAILER_LEN] = datagram[TunnelHeader::WIRE_LEN + payload_len..expected]
            .try_into()
            .unwrap();
        if !verify_hmac_sha256_parts(mac_key, &[hdr_bytes, payload], &tag) {
            return Err(TunnelError::AuthenticationFailed);
        }
        Ok((header, payload.to_vec()))
    } else {
        let expected = TunnelHeader::WIRE_LEN + payload_len;
        if datagram.len() != expected {
            return Err(TunnelError::LengthMismatch {
                expected,
                actual: datagram.len(),
            });
        }
        Ok((header, datagram[TunnelHeader::WIRE_LEN..expected].to_vec()))
    }
}

/// Fixed 40-byte canonical payload for [`TunnelMessageType::Moved`] replies sent during L4 cutover.
///
/// The moved sandbox's `job_id` and `network_id` are carried in the enclosing [`TunnelHeader`].
///
/// Wire layout (little-endian, naturally aligned, zero implicit padding):
/// - `0..8`: `new_worker_id: u64`
/// - `8..16`: `new_epoch: u64` ([`PlacementEpoch`])
/// - `16..18`: `new_region_id: u16`
/// - `18`: `addr_family: u8` (`4` = IPv4, `6` = IPv6)
/// - `19`: `reserved0: u8` (`0`)
/// - `20..22`: `new_worker_port: u16`
/// - `22..24`: `reserved1: u16` (`0`)
/// - `24..40`: `ip_bytes: [u8; 16]` (IPv4 in `24..28` with `28..40` all zero; IPv6 in `24..40`)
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
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.new_worker_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.new_epoch.0.to_le_bytes());
        out[16..18].copy_from_slice(&self.new_region_id.to_le_bytes());
        match self.new_worker_addr {
            SocketAddr::V4(v4) => {
                out[18] = 4;
                out[20..22].copy_from_slice(&v4.port().to_le_bytes());
                out[24..28].copy_from_slice(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                out[18] = 6;
                out[20..22].copy_from_slice(&v6.port().to_le_bytes());
                out[24..40].copy_from_slice(&v6.ip().octets());
            }
        }
        out
    }

    /// Decode a 40-byte `Moved` payload.
    pub fn decode(buf: &[u8]) -> Result<Self, TunnelError> {
        if buf.len() != Self::WIRE_LEN {
            return Err(TunnelError::InvalidMovedPayload);
        }
        if buf[19] != 0 || buf[22..24] != [0, 0] {
            return Err(TunnelError::NonZeroReserved);
        }
        let new_worker_id = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let new_epoch = PlacementEpoch(u64::from_le_bytes(buf[8..16].try_into().unwrap()));
        let new_region_id = u16::from_le_bytes([buf[16], buf[17]]);
        let port = u16::from_le_bytes([buf[20], buf[21]]);
        let ip = match buf[18] {
            4 => {
                if buf[28..40].iter().any(|&b| b != 0) {
                    return Err(TunnelError::NonZeroReserved);
                }
                IpAddr::V4(Ipv4Addr::new(buf[24], buf[25], buf[26], buf[27]))
            }
            6 => {
                let octets: [u8; 16] = buf[24..40].try_into().unwrap();
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            _ => return Err(TunnelError::InvalidMovedPayload),
        };
        Ok(Self {
            new_worker_id,
            new_epoch,
            new_region_id,
            new_worker_addr: SocketAddr::new(ip, port),
        })
    }
}

/// Encode an unauthenticated `Moved` control frame (`TunnelHeader || MovedPayload`).
pub fn encode_moved_frame(
    job_id: JobId,
    network_id: u64,
    src_region_id: u16,
    dst_region_id: u16,
    moved: &MovedPayload,
) -> Result<[u8; TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN], TunnelError> {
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

/// Encode an unauthenticated `UnknownSandbox` control frame (`TunnelHeader` with empty payload).
pub fn encode_unknown_sandbox_frame(
    job_id: JobId,
    network_id: u64,
    epoch: PlacementEpoch,
    src_region_id: u16,
    dst_region_id: u16,
) -> Result<[u8; TunnelHeader::WIRE_LEN], TunnelError> {
    let hdr =
        TunnelHeader::unknown_sandbox(job_id, network_id, epoch, src_region_id, dst_region_id);
    hdr.encode()
}

// ============================================================================
// Tunnel Transport Trait + Real Non-Blocking UDP Socket Transport
// ============================================================================

/// Underlying datagram transport used by a switch to exchange tunnel packets
/// with peer switches and edge nodes.
pub trait TunnelTransport: Send + Sync {
    /// Local bound socket address of this transport.
    fn local_addr(&self) -> SocketAddr;

    /// Send a raw tunnel datagram to `dst`.
    fn send_to(&self, dst: SocketAddr, datagram: &[u8]) -> Result<usize, TunnelError>;

    /// Non-blocking receive of one datagram into `buf`, returning `Ok(Some((len, peer_addr)))`
    /// if a datagram was available or `Ok(None)` if the socket would block.
    fn try_recv_from(&self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, TunnelError>;

    /// Pollable fd that becomes readable when a datagram arrives. `None`: the switch loop polls.
    fn recv_fd(&self) -> Option<RawFd> {
        None
    }

    /// Socket to pass to a successor during live upgrade, if this transport owns one.
    fn handover_socket(&self) -> Option<BorrowedFd<'_>> {
        None
    }

    /// Send the datagrams laid end to end in `buf` to `dst`, in order: each is `seg` bytes
    /// except the last, which may be shorter. At most [`MAX_GSO_SEGMENTS`] datagrams and
    /// [`MAX_GSO_BYTES`] bytes. Returns how many were sent; the default sends one at a time.
    fn send_segments(&self, dst: SocketAddr, buf: &[u8], seg: usize) -> usize {
        buf.chunks(seg.max(1))
            .filter(|d| self.send_to(dst, d).is_ok())
            .count()
    }
}

/// Best-effort configuration of `SO_RCVBUF` and `SO_SNDBUF` on a standard [`UdpSocket`].
///
/// Requests `recv_bytes` and `send_bytes` (when non-zero) via [`socket2::SockRef`].
/// Never fails socket creation if the kernel clamps or rejects large buffer sizes
/// (for example inside restricted containers). On platforms that return `ENOBUFS`
/// instead of clamping, steps down by halves down to `256 KiB` so the socket still
/// claims the largest buffer the kernel permits.
///
/// Returns the kernel-reported `(effective_recv_bytes, effective_send_bytes)`
/// (or `0` if querying an option fails).
pub fn configure_udp_socket_buffers(
    sock: &UdpSocket,
    recv_bytes: usize,
    send_bytes: usize,
) -> (usize, usize) {
    let sock_ref = SockRef::from(sock);
    apply_udp_buf_best_effort(recv_bytes, |sz| sock_ref.set_recv_buffer_size(sz));
    apply_udp_buf_best_effort(send_bytes, |sz| sock_ref.set_send_buffer_size(sz));
    let effective_recv = sock_ref.recv_buffer_size().unwrap_or(0);
    let effective_send = sock_ref.send_buffer_size().unwrap_or(0);
    (effective_recv, effective_send)
}

fn apply_udp_buf_best_effort(target: usize, mut apply: impl FnMut(usize) -> io::Result<()>) {
    let mut size = target.min(i32::MAX as usize);
    while size > 0 {
        if apply(size).is_ok() {
            return;
        }
        let next = size / 2;
        if next < 256 * 1024 {
            break;
        }
        size = next;
    }
}

/// Real non-blocking UDP socket implementation of [`TunnelTransport`].
///
/// [`TunnelTransport::send_segments`] hands the kernel all its datagrams in one `sendmsg` with
/// `UDP_SEGMENT` where the kernel supports it, and falls back to one send per datagram when it
/// refuses.
pub struct UdpTunnelTransport {
    socket: UdpSocket,
    local_addr: SocketAddr,
    effective_recv_buf: usize,
    effective_send_buf: usize,
    gso: AtomicBool,
}

impl UdpTunnelTransport {
    /// Bind a new non-blocking UDP socket configured with [`DEFAULT_UDP_SOCKET_BUF_BYTES`]
    /// (`4 MiB`) receive and send socket buffers (use `127.0.0.1:0` in tests for automatic
    /// port allocation).
    pub fn bind(addr: SocketAddr) -> Result<Self, TunnelError> {
        Self::bind_with_buffer_sizes(
            addr,
            DEFAULT_UDP_SOCKET_BUF_BYTES,
            DEFAULT_UDP_SOCKET_BUF_BYTES,
        )
    }

    /// Bind a new non-blocking UDP socket requesting explicit `(recv_bytes, send_bytes)`
    /// `SO_RCVBUF` / `SO_SNDBUF` sizes (best-effort; `0` preserves the OS default).
    pub fn bind_with_buffer_sizes(
        addr: SocketAddr,
        recv_bytes: usize,
        send_bytes: usize,
    ) -> Result<Self, TunnelError> {
        let socket = UdpSocket::bind(addr)?;
        let transport = Self::from_socket(socket)?;
        if recv_bytes > 0 || send_bytes > 0 {
            Ok(transport.with_socket_buffer_sizes(recv_bytes, send_bytes))
        } else {
            Ok(transport)
        }
    }

    /// Wrap an already-bound UDP datagram [`UdpSocket`] without changing `SO_RCVBUF`/`SO_SNDBUF`,
    /// reading the kernel's effective sizes instead (call [`Self::with_socket_buffer_sizes`]
    /// afterwards if different sizes are wanted).
    ///
    /// The descriptor may share its open file description with a running switch (live-upgrade
    /// prepare), so adopting it must not change that switch's socket buffers; non-blocking mode
    /// is still set because the active side's socket is already non-blocking.
    pub fn from_socket(socket: UdpSocket) -> Result<Self, TunnelError> {
        let sock_ref = SockRef::from(&socket);
        let sock_type = sock_ref.r#type()?;
        if sock_type != socket2::Type::DGRAM {
            return Err(TunnelError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tunnel socket must be a datagram socket (SOCK_DGRAM)",
            )));
        }
        let local_addr = socket.local_addr()?;
        if local_addr.port() == 0 {
            return Err(TunnelError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tunnel socket must be bound to a non-zero port",
            )));
        }
        socket.set_nonblocking(true)?;
        let effective_recv_buf = sock_ref.recv_buffer_size().unwrap_or(0);
        let effective_send_buf = sock_ref.send_buffer_size().unwrap_or(0);
        let gso = AtomicBool::new(gso_supported(&socket));
        Ok(Self {
            socket,
            local_addr,
            effective_recv_buf,
            effective_send_buf,
            gso,
        })
    }

    /// Reconfigure `SO_RCVBUF` and `SO_SNDBUF` (best-effort) on this transport and return `self`.
    pub fn with_socket_buffer_sizes(mut self, recv_bytes: usize, send_bytes: usize) -> Self {
        let (effective_recv_buf, effective_send_buf) =
            configure_udp_socket_buffers(&self.socket, recv_bytes, send_bytes);
        self.effective_recv_buf = effective_recv_buf;
        self.effective_send_buf = effective_send_buf;
        self
    }

    /// Return the kernel-reported `(effective_recv_bytes, effective_send_bytes)` socket
    /// buffer sizes (`SO_RCVBUF`, `SO_SNDBUF`).
    #[inline]
    pub fn effective_socket_buffer_sizes(&self) -> (usize, usize) {
        (self.effective_recv_buf, self.effective_send_buf)
    }

    /// Whether [`TunnelTransport::send_segments`] still hands the kernel one `UDP_SEGMENT`
    /// send; cleared when the kernel lacks it or a send shows the device cannot segment.
    pub fn gso_enabled(&self) -> bool {
        self.gso.load(Ordering::Relaxed)
    }

    /// Stop using `UDP_SEGMENT`: every datagram is sent on its own.
    pub fn disable_gso(&self) {
        self.gso.store(false, Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
fn gso_supported(sock: &UdpSocket) -> bool {
    nix::sys::socket::getsockopt(sock, nix::sys::socket::sockopt::UdpGsoSegment).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn gso_supported(_: &UdpSocket) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn gso_send(sock: &UdpSocket, dst: SocketAddr, buf: &[u8], seg: usize) -> nix::Result<usize> {
    use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrStorage, sendmsg};
    let seg = u16::try_from(seg).map_err(|_| nix::errno::Errno::EINVAL)?;
    sendmsg(
        sock.as_raw_fd(),
        &[io::IoSlice::new(buf)],
        &[ControlMessage::UdpGsoSegments(&seg)],
        MsgFlags::empty(),
        Some(&SockaddrStorage::from(dst)),
    )
}

impl TunnelTransport for UdpTunnelTransport {
    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn send_to(&self, dst: SocketAddr, datagram: &[u8]) -> Result<usize, TunnelError> {
        Ok(self.socket.send_to(datagram, dst)?)
    }

    fn try_recv_from(&self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, TunnelError> {
        match self.socket.recv_from(buf) {
            Ok((n, src)) => Ok(Some((n, src))),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(TunnelError::Io(e)),
        }
    }

    fn recv_fd(&self) -> Option<RawFd> {
        Some(self.socket.as_raw_fd())
    }

    fn handover_socket(&self) -> Option<BorrowedFd<'_>> {
        Some(self.socket.as_fd())
    }

    fn send_segments(&self, dst: SocketAddr, buf: &[u8], seg: usize) -> usize {
        #[cfg(target_os = "linux")]
        if seg > 0 && buf.len() > seg && self.gso_enabled() {
            use nix::errno::Errno;
            match gso_send(&self.socket, dst, buf, seg) {
                Ok(_) => return buf.len().div_ceil(seg),
                // No UDP_SEGMENT here, or a device without checksum offload: never again.
                Err(Errno::EIO | Errno::ENOPROTOOPT | Errno::EOPNOTSUPP) => self.disable_gso(),
                // This send only (too many segments, a segment beyond the path MTU, a full
                // buffer): one datagram at a time, each succeeding or failing on its own.
                Err(_) => {}
            }
        }
        buf.chunks(seg.max(1))
            .filter(|d| self.socket.send_to(d, dst).is_ok())
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_nonces(
        g: &NonceGenerator,
        n: usize,
    ) -> std::collections::HashSet<[u8; AEAD_NONCE_LEN]> {
        (0..n).map(|_| g.next_prefix(0).nonce()).collect()
    }

    #[test]
    fn switch_instances_under_one_key_never_reuse_a_nonce() {
        let a = first_nonces(&NonceGenerator::new(), 1000);
        let b = first_nonces(&NonceGenerator::new(), 1000);
        assert!(a.is_disjoint(&b));
    }

    #[test]
    fn header_version_negotiation_and_n_minus_1_round_trip() {
        assert_eq!(negotiate_tunnel_version(1, 2, 1, 1), Some(1));
        assert_eq!(negotiate_tunnel_version(1, 2, 1, 2), Some(2));
        assert_eq!(negotiate_tunnel_version(2, 2, 1, 1), None);

        let mut hdr = TunnelHeader::data(
            JobId::new(7, 42),
            999,
            PlacementEpoch(12),
            1,
            1,
            TunnelFlags::EGRESS_RETURN,
            128,
        );
        hdr.version = MIN_TUNNEL_PROTOCOL_VERSION;
        let raw = hdr.encode().unwrap();
        assert_eq!(raw.len(), 48);
        assert_eq!(TunnelHeader::decode(&raw).unwrap(), hdr);
    }

    #[test]
    fn inter_region_aead_round_trip_and_tamper_rejection() {
        let crypto = TunnelCrypto {
            inter_region_key: [0x42u8; 32],
            inter_region_key_id: 3,
            intra_region_key: Some([0x11u8; 32]),
        };
        let nonce_gen = NonceGenerator::new();
        let hdr = TunnelHeader::data(
            JobId::new(2, 55),
            100,
            PlacementEpoch(3),
            1,
            2,
            TunnelFlags::NONE,
            0,
        );
        let payload = b"secret cross-region inner ip packet";
        let wire = encode_tunnel_datagram(hdr, payload, &crypto, &nonce_gen).unwrap();
        assert_eq!(
            wire.len(),
            TunnelHeader::WIRE_LEN + AEAD_ENVELOPE_OVERHEAD + payload.len()
        );
        let (dec_hdr, dec_payload) = decode_tunnel_datagram(&wire, 2, &crypto).unwrap();
        assert!(dec_hdr.flags.contains(TunnelFlags::ENCRYPTED));
        assert_eq!(dec_hdr.network_id, 100);
        assert_eq!(dec_hdr.job_id, JobId::new(2, 55));
        assert_eq!(dec_payload, payload);

        // Tampering with AAD (network_id byte at offset 24) must fail authentication!
        let mut tampered_aad = wire.clone();
        tampered_aad[24] ^= 0x01;
        assert!(matches!(
            decode_tunnel_datagram(&tampered_aad, 2, &crypto),
            Err(TunnelError::AuthenticationFailed)
        ));

        // Tampering with AEAD envelope prefix (key_id/seq at offset 56) must fail authentication!
        let mut tampered_prefix = wire.clone();
        tampered_prefix[56] ^= 0x01;
        assert!(matches!(
            decode_tunnel_datagram(&tampered_prefix, 2, &crypto),
            Err(TunnelError::AuthenticationFailed)
        ));

        // Tampering with ciphertext must fail authentication!
        let mut tampered_ct = wire.clone();
        tampered_ct[TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN] ^= 0x80;
        assert!(matches!(
            decode_tunnel_datagram(&tampered_ct, 2, &crypto),
            Err(TunnelError::AuthenticationFailed)
        ));
    }

    #[test]
    fn intra_region_hmac_and_moved_and_unknown_sandbox_round_trip() {
        let crypto = TunnelCrypto {
            inter_region_key: [0x42u8; 32],
            inter_region_key_id: 0,
            intra_region_key: Some([0x11u8; 32]),
        };
        let nonce_gen = NonceGenerator::new();

        let moved = MovedPayload {
            new_worker_id: 42,
            new_epoch: PlacementEpoch(9),
            new_region_id: 2,
            new_worker_addr: "127.0.0.1:54321".parse().unwrap(),
        };
        let bytes = moved.encode();
        assert_eq!(bytes.len(), 40);
        assert_eq!(MovedPayload::decode(&bytes).unwrap(), moved);

        let moved_hdr = TunnelHeader::moved(JobId::new(3, 999), 50, PlacementEpoch(9), 1, 1);
        let wire = encode_tunnel_datagram(moved_hdr, &bytes, &crypto, &nonce_gen).unwrap();
        assert_eq!(
            wire.len(),
            TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN + HMAC_TRAILER_LEN
        );
        let (dec_hdr, dec_body) = decode_tunnel_datagram(&wire, 1, &crypto).unwrap();
        assert_eq!(dec_hdr.msg_type, TunnelMessageType::Moved);
        assert!(dec_hdr.flags.contains(TunnelFlags::AUTHENTICATED));
        assert_eq!(MovedPayload::decode(&dec_body).unwrap(), moved);

        let unk =
            encode_unknown_sandbox_frame(JobId::new(3, 999), 50, PlacementEpoch(9), 1, 1).unwrap();
        let dec_unk = TunnelHeader::decode(&unk).unwrap();
        assert_eq!(dec_unk.msg_type, TunnelMessageType::UnknownSandbox);
        assert_eq!(dec_unk.payload_len, 0);
    }

    #[cfg(target_os = "linux")]
    fn read_linux_sysctl_usize(path: &str) -> Option<usize> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    #[test]
    fn udp_tunnel_transport_scales_socket_buffers_to_4mib_default() {
        let transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap())
            .expect("bind UdpTunnelTransport");
        let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
        assert!(eff_recv > 0, "expected non-zero effective SO_RCVBUF");
        assert!(eff_send > 0, "expected non-zero effective SO_SNDBUF");

        #[cfg(target_os = "linux")]
        {
            const DEFAULT_212K: usize = 212 * 1024;
            if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
                let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(rmem_max);
                assert!(
                    eff_recv >= expected_min,
                    "expected effective SO_RCVBUF ({eff_recv}) >= min(4 MiB, rmem_max={rmem_max}) = {expected_min}"
                );
                if rmem_max > DEFAULT_212K {
                    assert!(
                        eff_recv > DEFAULT_212K,
                        "expected effective SO_RCVBUF ({eff_recv}) to exceed default 212 KiB"
                    );
                }
            }
            if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
                let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(wmem_max);
                assert!(
                    eff_send >= expected_min,
                    "expected effective SO_SNDBUF ({eff_send}) >= min(4 MiB, wmem_max={wmem_max}) = {expected_min}"
                );
                if wmem_max > DEFAULT_212K {
                    assert!(
                        eff_send > DEFAULT_212K,
                        "expected effective SO_SNDBUF ({eff_send}) to exceed default 212 KiB"
                    );
                }
            }
        }
    }

    #[test]
    fn udp_tunnel_transport_custom_and_clamped_buffer_sizes_never_fail() {
        let transport =
            UdpTunnelTransport::bind_with_buffer_sizes("127.0.0.1:0".parse().unwrap(), 0, 0)
                .expect("bind with OS default buffers")
                .with_socket_buffer_sizes(1024 * 1024, 512 * 1024);
        let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
        assert!(eff_recv > 0);
        assert!(eff_send > 0);

        #[cfg(target_os = "linux")]
        {
            if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
                assert!(eff_recv >= (1024 * 1024).min(rmem_max));
            }
            if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
                assert!(eff_send >= (512 * 1024).min(wmem_max));
            }
        }

        // Requesting an oversized buffer must be best-effort and never fail bind.
        let huge = UdpTunnelTransport::bind_with_buffer_sizes(
            "127.0.0.1:0".parse().unwrap(),
            512 * 1024 * 1024,
            512 * 1024 * 1024,
        )
        .expect("oversized SO_RCVBUF/SO_SNDBUF request must degrade gracefully");
        let (huge_recv, huge_send) = huge.effective_socket_buffer_sizes();
        assert!(huge_recv > 0);
        assert!(huge_send > 0);
    }

    #[cfg(target_os = "linux")]
    fn fd_is_nonblocking(fd: BorrowedFd<'_>) -> bool {
        // O_NONBLOCK is 0o4000 on Linux x86_64 and aarch64 (asm-generic/fcntl.h).
        const O_NONBLOCK: u64 = 0o4000;
        let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
        let contents = std::fs::read_to_string(&path).expect("read /proc/self/fdinfo");
        let raw = contents
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .expect("flags line in /proc/self/fdinfo")
            .trim();
        let flags = u64::from_str_radix(raw, 8).expect("octal flags in /proc/self/fdinfo");
        (flags & O_NONBLOCK) != 0
    }

    fn assert_fd_nonblocking(fd: BorrowedFd<'_>, expected: bool, msg: &str) {
        #[cfg(target_os = "linux")]
        assert_eq!(fd_is_nonblocking(fd), expected, "{msg}");
        #[cfg(not(target_os = "linux"))]
        let _ = (fd, expected, msg);
    }

    #[test]
    fn udp_tunnel_transport_from_socket_and_handover_socket() {
        let raw = UdpSocket::bind("127.0.0.1:0").expect("bind raw UdpSocket");
        let expected_addr = raw.local_addr().unwrap();
        let (before_recv, before_send) = configure_udp_socket_buffers(&raw, 64 * 1024, 96 * 1024);
        assert_fd_nonblocking(raw.as_fd(), false, "fresh UdpSocket must start blocking");
        let transport = UdpTunnelTransport::from_socket(raw).expect("from_socket");
        assert_eq!(transport.local_addr(), expected_addr);
        let fd = transport.handover_socket().expect("handover_socket");
        assert_fd_nonblocking(fd, true, "from_socket must set O_NONBLOCK");
        let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
        assert!(eff_recv > 0);
        assert!(eff_send > 0);
        assert_eq!((eff_recv, eff_send), (before_recv, before_send));
        assert_eq!(SockRef::from(&fd).recv_buffer_size().unwrap(), before_recv);
        assert_eq!(SockRef::from(&fd).send_buffer_size().unwrap(), before_send);
        let mut buf = [0u8; 64];
        assert!(transport.try_recv_from(&mut buf).unwrap().is_none());
    }

    #[test]
    fn udp_tunnel_transport_from_socket_rejects_invalid_descriptors_without_mutating() {
        // 1. Bound TCP listener (SOCK_STREAM, not SOCK_DGRAM).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TcpListener");
        assert_fd_nonblocking(listener.as_fd(), false, "TcpListener must start blocking");
        let tcp_dup = listener
            .as_fd()
            .try_clone_to_owned()
            .expect("dup TcpListener fd");
        let err = UdpTunnelTransport::from_socket(UdpSocket::from(tcp_dup))
            .err()
            .expect("from_socket must reject SOCK_STREAM");
        assert!(
            matches!(err, TunnelError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput),
            "expected InvalidInput for TCP listener, got {err:?}"
        );
        assert_fd_nonblocking(
            listener.as_fd(),
            false,
            "rejected TcpListener must keep its blocking flag",
        );

        // 2. Unbound UDP socket (SOCK_DGRAM, local port 0).
        let unbound = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .expect("create unbound UDP socket");
        assert_fd_nonblocking(
            unbound.as_fd(),
            false,
            "unbound UDP socket must start blocking",
        );
        let unbound_dup = unbound
            .as_fd()
            .try_clone_to_owned()
            .expect("dup unbound UDP fd");
        let err = UdpTunnelTransport::from_socket(UdpSocket::from(unbound_dup))
            .err()
            .expect("from_socket must reject unbound UDP socket");
        assert!(
            matches!(err, TunnelError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput),
            "expected InvalidInput for unbound UDP socket, got {err:?}"
        );
        assert_fd_nonblocking(
            unbound.as_fd(),
            false,
            "rejected unbound UDP socket must keep its blocking flag",
        );

        // 3. Non-socket descriptor (pipe reader).
        let (pipe_reader, _pipe_writer) = std::io::pipe().expect("create pipe");
        assert_fd_nonblocking(
            pipe_reader.as_fd(),
            false,
            "pipe reader must start blocking",
        );
        let pipe_dup = pipe_reader
            .as_fd()
            .try_clone_to_owned()
            .expect("dup pipe reader fd");
        let err = UdpTunnelTransport::from_socket(UdpSocket::from(pipe_dup))
            .err()
            .expect("from_socket must reject non-socket pipe fd");
        assert!(
            matches!(err, TunnelError::Io(_)),
            "expected Io error for pipe fd, got {err:?}"
        );
        assert_fd_nonblocking(
            pipe_reader.as_fd(),
            false,
            "rejected pipe fd must keep its blocking flag",
        );
    }
}
