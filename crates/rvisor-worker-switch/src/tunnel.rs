//! Cross-worker and worker-to-edge UDP tunnel wire protocol, authenticated /
//! encrypted encapsulation, `Moved` control frames, and UDP socket transport.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use crate::crypto::{
    AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN, SHA256_LEN, aead_open_in_place, aead_seal_in_place,
    hmac_sha256_parts, verify_hmac_sha256_parts,
};

/// Wire magic bytes for a [`TunnelHeader`] (`"RVTN"`).
pub const TUNNEL_MAGIC: [u8; 4] = *b"RVTN";

/// Current UDP tunnel protocol version (`N`).
pub const TUNNEL_PROTOCOL_VERSION: u16 = 2;

/// Oldest UDP tunnel protocol version accepted (`N - 1`).
pub const MIN_TUNNEL_PROTOCOL_VERSION: u16 = 1;

/// Maximum inner payload bytes carried in a single tunnel UDP datagram.
pub const MAX_TUNNEL_PAYLOAD_LEN: usize = 65_000;

/// Bitflags carried in [`TunnelHeader::flags`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct TunnelFlags(pub u16);

impl TunnelFlags {
    /// Normal sandbox-to-sandbox data packet.
    pub const DATA: Self = Self(1 << 0);
    /// Control reply announcing that a sandbox moved to a newer `(worker, epoch)`.
    pub const MOVED_CONTROL: Self = Self(1 << 1);
    /// Authenticated edge-to-sandbox control-endpoint packet (exec/PTY).
    pub const CONTROL_ENDPOINT: Self = Self(1 << 2);
    /// Dedicated public ingress packet (or reply on an ingress flow).
    pub const DEDICATED_INGRESS: Self = Self(1 << 3);
    /// Payload is encrypted & authenticated with RFC 8439 ChaCha20-Poly1305
    /// (required for inter-region tunnels; header is AAD).
    pub const ENCRYPTED: Self = Self(1 << 4);
    /// Header + payload are authenticated with an appended HMAC-SHA256 tag
    /// using the intra-region `tunnel_key`.
    pub const AUTHENTICATED: Self = Self(1 << 5);
    /// Outbound internet egress packet (switch -> edge).
    pub const EGRESS_OUTBOUND: Self = Self(1 << 6);
    /// Return internet egress packet (edge -> switch).
    pub const EGRESS_RETURN: Self = Self(1 << 7);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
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
    UnsupportedVersion(u16),
    NonZeroReserved,
    PayloadTooLarge(usize),
    LengthMismatch { expected: usize, actual: usize },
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

/// Returns `true` if `version` is within `[N - 1, N]`.
#[inline]
pub const fn is_supported_tunnel_version(version: u16) -> bool {
    version >= MIN_TUNNEL_PROTOCOL_VERSION && version <= TUNNEL_PROTOCOL_VERSION
}

/// Fixed 56-byte binary header for all cross-worker and worker-to-edge UDP tunnels.
///
/// Layout (little-endian, zero implicit padding):
/// - `0..4`: `magic` (`"RVTN"`)
/// - `4..6`: `version: u16` (`N` / `N - 1`)
/// - `6..8`: `flags: u16` ([`TunnelFlags`])
/// - `8..16`: `src_network_id: u64`
/// - `16..26`: `dst_job_id: [u8; 10]` ([`JobId`])
/// - `26..28`: `src_region_id: u16`
/// - `28..30`: `dst_region_id: u16`
/// - `30..32`: `reserved: u16` (`0`)
/// - `32..40`: `epoch: u64` ([`PlacementEpoch`])
/// - `40..52`: `nonce: [u8; 12]`
/// - `52..56`: `payload_len: u32`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TunnelHeader {
    pub version: u16,
    pub flags: TunnelFlags,
    pub src_network_id: u64,
    pub dst_job_id: JobId,
    pub src_region_id: u16,
    pub dst_region_id: u16,
    pub epoch: PlacementEpoch,
    pub nonce: [u8; AEAD_NONCE_LEN],
    pub payload_len: u32,
}

impl TunnelHeader {
    /// Fixed binary size in bytes.
    pub const WIRE_LEN: usize = 56;

    /// Encode this header into a fixed 56-byte array.
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], TunnelError> {
        if !is_supported_tunnel_version(self.version) {
            return Err(TunnelError::UnsupportedVersion(self.version));
        }
        if (self.payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(TunnelError::PayloadTooLarge(self.payload_len as usize));
        }
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&TUNNEL_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.0.to_le_bytes());
        out[8..16].copy_from_slice(&self.src_network_id.to_le_bytes());
        out[16..26].copy_from_slice(&self.dst_job_id.to_le_bytes());
        out[26..28].copy_from_slice(&self.src_region_id.to_le_bytes());
        out[28..30].copy_from_slice(&self.dst_region_id.to_le_bytes());
        // 30..32 reserved zero
        out[32..40].copy_from_slice(&self.epoch.0.to_le_bytes());
        out[40..52].copy_from_slice(&self.nonce);
        out[52..56].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(out)
    }

    /// Decode a header from its fixed 56-byte wire representation.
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
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if !is_supported_tunnel_version(version) {
            return Err(TunnelError::UnsupportedVersion(version));
        }
        let flags = TunnelFlags(u16::from_le_bytes([buf[6], buf[7]]));
        let src_network_id = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let dst_job_id = JobId::from_le_bytes(buf[16..26].try_into().unwrap());
        let src_region_id = u16::from_le_bytes([buf[26], buf[27]]);
        let dst_region_id = u16::from_le_bytes([buf[28], buf[29]]);
        if version >= 2 && buf[30..32] != [0, 0] {
            return Err(TunnelError::NonZeroReserved);
        }
        let epoch = PlacementEpoch(u64::from_le_bytes(buf[32..40].try_into().unwrap()));
        let mut nonce = [0u8; AEAD_NONCE_LEN];
        nonce.copy_from_slice(&buf[40..52]);
        let payload_len = u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]);
        if (payload_len as usize) > MAX_TUNNEL_PAYLOAD_LEN {
            return Err(TunnelError::PayloadTooLarge(payload_len as usize));
        }
        Ok(Self {
            version,
            flags,
            src_network_id,
            dst_job_id,
            src_region_id,
            dst_region_id,
            epoch,
            nonce,
            payload_len,
        })
    }
}

/// Cryptographic keys used to protect UDP tunnel datagrams.
#[derive(Clone, Debug)]
pub struct TunnelCrypto {
    /// 32-byte ChaCha20-Poly1305 key for authenticated & encrypted inter-region tunnels.
    pub inter_region_key: [u8; AEAD_KEY_LEN],
    /// Optional 32-byte HMAC-SHA256 key (`JoinResponse.tunnel_key`) for intra-region MAC.
    pub intra_region_key: Option<[u8; AEAD_KEY_LEN]>,
}

/// Monotonic per-switch 96-bit nonce generator guaranteeing unique AEAD nonces.
pub struct NonceGenerator {
    worker_prefix: [u8; 4],
    counter: AtomicU64,
}

impl NonceGenerator {
    /// Construct a nonce generator seeded by `worker_id` (and optional salt).
    pub fn new(worker_id: WorkerId, salt: u32) -> Self {
        let prefix = ((worker_id as u32) ^ salt).to_le_bytes();
        Self {
            worker_prefix: prefix,
            counter: AtomicU64::new(1),
        }
    }

    /// Allocate the next unique 12-byte ChaCha20-Poly1305 nonce.
    #[inline]
    pub fn next(&self) -> [u8; AEAD_NONCE_LEN] {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut nonce = [0u8; AEAD_NONCE_LEN];
        nonce[0..4].copy_from_slice(&self.worker_prefix);
        nonce[4..12].copy_from_slice(&seq.to_le_bytes());
        nonce
    }
}

/// Encode and protect a tunnel datagram according to its region pair and crypto settings.
///
/// - Whenever `header.src_region_id != header.dst_region_id` (or `ENCRYPTED` is set),
///   the payload is encrypted with ChaCha20-Poly1305 using `header` as AAD and a 16-byte
///   Poly1305 tag is appended.
/// - Otherwise, if `crypto.intra_region_key` is present (or `AUTHENTICATED` is set),
///   a 32-byte HMAC-SHA256 tag over `header || payload` is appended.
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
    let encrypt = inter_region || header.flags.contains(TunnelFlags::ENCRYPTED);

    if encrypt {
        header.flags = header.flags.union(TunnelFlags::ENCRYPTED);
        if header.nonce == [0u8; AEAD_NONCE_LEN] {
            header.nonce = nonce_gen.next();
        }
        let hdr_bytes = header.encode()?;
        let mut out = Vec::with_capacity(TunnelHeader::WIRE_LEN + payload.len() + AEAD_TAG_LEN);
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(payload);
        let tag = aead_seal_in_place(
            &crypto.inter_region_key,
            &header.nonce,
            &hdr_bytes,
            &mut out[TunnelHeader::WIRE_LEN..],
        );
        out.extend_from_slice(&tag);
        Ok(out)
    } else if let Some(mac_key) = &crypto.intra_region_key {
        header.flags = header.flags.union(TunnelFlags::AUTHENTICATED);
        let hdr_bytes = header.encode()?;
        let mac = hmac_sha256_parts(mac_key, &[&hdr_bytes, payload]);
        let mut out = Vec::with_capacity(TunnelHeader::WIRE_LEN + payload.len() + SHA256_LEN);
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(payload);
        out.extend_from_slice(&mac);
        Ok(out)
    } else {
        let hdr_bytes = header.encode()?;
        let mut out = Vec::with_capacity(TunnelHeader::WIRE_LEN + payload.len());
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(payload);
        Ok(out)
    }
}

/// Decode, authenticate, and (if encrypted) decrypt a received tunnel datagram.
pub fn decode_tunnel_datagram(
    datagram: &[u8],
    local_region_id: u16,
    crypto: &TunnelCrypto,
) -> Result<(TunnelHeader, Vec<u8>), TunnelError> {
    let header = TunnelHeader::decode(datagram)?;
    let hdr_bytes = &datagram[..TunnelHeader::WIRE_LEN];
    let payload_len = header.payload_len as usize;

    let inter_region =
        header.src_region_id != local_region_id || header.src_region_id != header.dst_region_id;
    if inter_region && !header.flags.contains(TunnelFlags::ENCRYPTED) {
        return Err(TunnelError::UnencryptedInterRegion);
    }

    if header.flags.contains(TunnelFlags::ENCRYPTED) {
        let expected = TunnelHeader::WIRE_LEN + payload_len + AEAD_TAG_LEN;
        if datagram.len() != expected {
            return Err(TunnelError::LengthMismatch {
                expected,
                actual: datagram.len(),
            });
        }
        let mut payload =
            datagram[TunnelHeader::WIRE_LEN..TunnelHeader::WIRE_LEN + payload_len].to_vec();
        let tag: [u8; AEAD_TAG_LEN] = datagram[TunnelHeader::WIRE_LEN + payload_len..expected]
            .try_into()
            .unwrap();
        aead_open_in_place(
            &crypto.inter_region_key,
            &header.nonce,
            hdr_bytes,
            &mut payload,
            &tag,
        )
        .map_err(|_| TunnelError::AuthenticationFailed)?;
        Ok((header, payload))
    } else if header.flags.contains(TunnelFlags::AUTHENTICATED) || crypto.intra_region_key.is_some()
    {
        if !header.flags.contains(TunnelFlags::AUTHENTICATED) {
            return Err(TunnelError::MissingIntraRegionAuth);
        }
        let Some(mac_key) = &crypto.intra_region_key else {
            return Err(TunnelError::AuthenticationFailed);
        };
        let expected = TunnelHeader::WIRE_LEN + payload_len + SHA256_LEN;
        if datagram.len() != expected {
            return Err(TunnelError::LengthMismatch {
                expected,
                actual: datagram.len(),
            });
        }
        let payload = &datagram[TunnelHeader::WIRE_LEN..TunnelHeader::WIRE_LEN + payload_len];
        let tag: [u8; SHA256_LEN] = datagram[TunnelHeader::WIRE_LEN + payload_len..expected]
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

/// Fixed 47-byte payload for `TunnelFlags::MOVED_CONTROL` replies sent during L4 cutover.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MovedControlPayload {
    pub job_id: JobId,
    pub new_worker_id: WorkerId,
    pub new_worker_addr: SocketAddr,
    pub new_region_id: u16,
    pub new_epoch: PlacementEpoch,
}

impl MovedControlPayload {
    pub const WIRE_LEN: usize = 47;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..10].copy_from_slice(&self.job_id.to_le_bytes());
        out[10..18].copy_from_slice(&self.new_worker_id.to_le_bytes());
        out[18..26].copy_from_slice(&self.new_epoch.0.to_le_bytes());
        out[26..28].copy_from_slice(&self.new_region_id.to_le_bytes());
        match self.new_worker_addr.ip() {
            IpAddr::V4(v4) => {
                out[28] = 4;
                out[29..33].copy_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out[28] = 6;
                out[29..45].copy_from_slice(&v6.octets());
            }
        }
        out[45..47].copy_from_slice(&self.new_worker_addr.port().to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, TunnelError> {
        if buf.len() != Self::WIRE_LEN {
            return Err(TunnelError::InvalidMovedPayload);
        }
        let job_id = JobId::from_le_bytes(buf[0..10].try_into().unwrap());
        let new_worker_id = u64::from_le_bytes(buf[10..18].try_into().unwrap());
        let new_epoch = PlacementEpoch(u64::from_le_bytes(buf[18..26].try_into().unwrap()));
        let new_region_id = u16::from_le_bytes([buf[26], buf[27]]);
        let ip = match buf[28] {
            4 => IpAddr::V4(Ipv4Addr::new(buf[29], buf[30], buf[31], buf[32])),
            6 => {
                let octets: [u8; 16] = buf[29..45].try_into().unwrap();
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            _ => return Err(TunnelError::InvalidMovedPayload),
        };
        let port = u16::from_le_bytes([buf[45], buf[46]]);
        Ok(Self {
            job_id,
            new_worker_id,
            new_worker_addr: SocketAddr::new(ip, port),
            new_region_id,
            new_epoch,
        })
    }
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
}

/// Real non-blocking UDP socket implementation of [`TunnelTransport`].
pub struct UdpTunnelTransport {
    socket: UdpSocket,
    local_addr: SocketAddr,
}

impl UdpTunnelTransport {
    /// Bind a new non-blocking UDP socket (use `127.0.0.1:0` in tests for automatic port allocation).
    pub fn bind(addr: SocketAddr) -> Result<Self, TunnelError> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;
        Ok(Self { socket, local_addr })
    }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inter_region_aead_round_trip_and_tamper_rejection() {
        let crypto = TunnelCrypto {
            inter_region_key: [0x42u8; 32],
            intra_region_key: Some([0x11u8; 32]),
        };
        let nonce_gen = NonceGenerator::new(7, 99);
        let hdr = TunnelHeader {
            version: TUNNEL_PROTOCOL_VERSION,
            flags: TunnelFlags::DATA,
            src_network_id: 100,
            dst_job_id: JobId::new(2, 55),
            src_region_id: 1,
            dst_region_id: 2,
            epoch: PlacementEpoch(3),
            nonce: [0u8; 12],
            payload_len: 0,
        };
        let payload = b"secret cross-region inner ip packet";
        let wire = encode_tunnel_datagram(hdr, payload, &crypto, &nonce_gen).unwrap();
        let (dec_hdr, dec_payload) = decode_tunnel_datagram(&wire, 2, &crypto).unwrap();
        assert!(dec_hdr.flags.contains(TunnelFlags::ENCRYPTED));
        assert_eq!(dec_hdr.src_network_id, 100);
        assert_eq!(dec_hdr.dst_job_id, JobId::new(2, 55));
        assert_eq!(dec_payload, payload);

        // Tampering with AAD (src_network_id byte in header) must fail authentication!
        let mut tampered_aad = wire.clone();
        tampered_aad[8] ^= 0x01;
        assert!(matches!(
            decode_tunnel_datagram(&tampered_aad, 2, &crypto),
            Err(TunnelError::AuthenticationFailed)
        ));

        // Tampering with ciphertext must fail authentication!
        let mut tampered_ct = wire.clone();
        tampered_ct[TunnelHeader::WIRE_LEN] ^= 0x80;
        assert!(matches!(
            decode_tunnel_datagram(&tampered_ct, 2, &crypto),
            Err(TunnelError::AuthenticationFailed)
        ));
    }

    #[test]
    fn moved_control_payload_round_trip() {
        let moved = MovedControlPayload {
            job_id: JobId::new(3, 999),
            new_worker_id: 42,
            new_worker_addr: "127.0.0.1:54321".parse().unwrap(),
            new_region_id: 2,
            new_epoch: PlacementEpoch(9),
        };
        let bytes = moved.encode();
        assert_eq!(MovedControlPayload::decode(&bytes).unwrap(), moved);
    }
}
