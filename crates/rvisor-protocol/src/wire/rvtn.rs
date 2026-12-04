//! Canonical wire constants for the `RVTN` dataplane UDP tunnel protocol.

pub use crate::magic::TUNNEL_MAGIC;

/// Current UDP tunnel protocol version (`N = 2`).
pub const TUNNEL_PROTOCOL_VERSION: u8 = 2;
/// Oldest UDP tunnel protocol version accepted (`N - 1 = 1`).
pub const MIN_TUNNEL_PROTOCOL_VERSION: u8 = 1;
/// Fixed wire size of `TunnelHeader` in bytes.
pub const TUNNEL_HEADER_LEN: usize = 48;
/// Fixed wire size of `MovedPayload` in bytes.
pub const MOVED_PAYLOAD_LEN: usize = 40;
/// Maximum inner payload bytes carried in a single tunnel UDP datagram.
pub const MAX_TUNNEL_PAYLOAD_LEN: usize = 65_000;
/// Wire size of the intra-region HMAC-SHA256 authentication trailer.
pub const HMAC_TRAILER_LEN: usize = 32;
/// Size of an RFC 8439 Poly1305 authentication tag in bytes.
pub const AEAD_TAG_LEN: usize = 16;

// ── Message type discriminants (header byte 5) ───────────────────────────────────────────────────

pub const MSG_TYPE_DATA: u8 = 0;
pub const MSG_TYPE_MOVED: u8 = 1;
pub const MSG_TYPE_UNKNOWN_SANDBOX: u8 = 2;
pub const MSG_TYPE_HAIRPIN_ENCAP: u8 = 3;

// ── Header flags (header bytes 6..8) ─────────────────────────────────────────────────────────────

pub const FLAG_DEDICATED_INGRESS: u16 = 1 << 0;
pub const FLAG_EGRESS_RETURN: u16 = 1 << 1;
pub const FLAG_CONTROL_ENDPOINT: u16 = 1 << 2;
pub const FLAG_HAIRPIN_RETURN: u16 = 1 << 3;
pub const FLAG_HAIRPIN_OUTBOUND: u16 = 1 << 4;
pub const FLAG_EGRESS_OUTBOUND: u16 = 1 << 5;
pub const FLAG_ENCRYPTED: u16 = 1 << 6;
pub const FLAG_AUTHENTICATED: u16 = 1 << 7;
pub const FLAG_EDGE_INGRESS: u16 = 1 << 8;
