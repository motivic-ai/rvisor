#![forbid(unsafe_code)]

//! HAProxy PROXY protocol v2 binary encoder and streaming parser.
//!
//! Shared-address edge proxy legs begin with a PROXY v2 preamble carrying the real client address.
//! The warden ALWAYS strips this preamble (never exposing it to the guest) and presents the parsed
//! client address as the guest socket's peer address in both `Terminate` and `Passthrough` modes.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Fixed 12-byte PROXY protocol v2 signature.
pub const PROXY_V2_SIG: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// Fixed header length before variable address + TLV payload.
pub const PROXY_V2_FIXED_HEADER_LEN: usize = 16;

/// Decoded PROXY protocol v2 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyV2Header {
    /// `LOCAL` command (health checks / unproxied local traffic).
    Local,
    /// `PROXY` command carrying real client (src) and proxy/target (dst) addresses.
    Proxy {
        client_addr: SocketAddr,
        dest_addr: SocketAddr,
    },
}

/// Errors while parsing a PROXY protocol v2 header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyV2Error {
    InvalidSignature,
    UnsupportedVersion(u8),
    InvalidCommand(u8),
    UnsupportedFamilyProtocol(u8),
    InvalidAddressLength { expected_min: usize, actual: usize },
}

/// Encodes a PROXY v2 `PROXY` header for TCP over IPv4 or IPv6 (with optional TLVs).
pub fn encode_proxy_v2(client_addr: SocketAddr, dest_addr: SocketAddr, tlvs: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROXY_V2_FIXED_HEADER_LEN + 36 + tlvs.len());
    out.extend_from_slice(&PROXY_V2_SIG);
    // Version = 2 (0x20), Command = PROXY (0x01)
    out.push(0x21);

    match (client_addr.ip(), dest_addr.ip()) {
        (IpAddr::V4(src_ip), IpAddr::V4(dst_ip)) => {
            // Family = AF_INET (0x10), Proto = STREAM (0x01)
            out.push(0x11);
            let payload_len = (12 + tlvs.len()) as u16;
            out.extend_from_slice(&payload_len.to_be_bytes());
            out.extend_from_slice(&src_ip.octets());
            out.extend_from_slice(&dst_ip.octets());
            out.extend_from_slice(&client_addr.port().to_be_bytes());
            out.extend_from_slice(&dest_addr.port().to_be_bytes());
        }
        (IpAddr::V6(src_ip), IpAddr::V6(dst_ip)) => {
            // Family = AF_INET6 (0x20), Proto = STREAM (0x01)
            out.push(0x21);
            let payload_len = (36 + tlvs.len()) as u16;
            out.extend_from_slice(&payload_len.to_be_bytes());
            out.extend_from_slice(&src_ip.octets());
            out.extend_from_slice(&dst_ip.octets());
            out.extend_from_slice(&client_addr.port().to_be_bytes());
            out.extend_from_slice(&dest_addr.port().to_be_bytes());
        }
        _ => panic!("client_addr and dest_addr must share the same IP family"),
    }

    out.extend_from_slice(tlvs);
    out
}

/// Encodes a PROXY v2 `LOCAL` header.
pub fn encode_proxy_v2_local() -> Vec<u8> {
    let mut out = Vec::with_capacity(PROXY_V2_FIXED_HEADER_LEN);
    out.extend_from_slice(&PROXY_V2_SIG);
    out.push(0x20); // Version 2, LOCAL
    out.push(0x00); // UNSPEC
    out.extend_from_slice(&0u16.to_be_bytes());
    out
}

/// Streaming parser for PROXY v2 headers.
///
/// Returns:
/// - `Ok(None)` if more bytes are needed before the full header is available.
/// - `Ok(Some((header, consumed_bytes)))` once the complete header (including TLVs) is parsed.
///   The caller MUST strip `consumed_bytes` from the front of the stream before passing
///   remaining bytes to either the TLS handler or the guest socket.
/// - `Err(err)` if the header is malformed.
pub fn parse_proxy_v2(buf: &[u8]) -> Result<Option<(ProxyV2Header, usize)>, ProxyV2Error> {
    // Check prefix signature as soon as bytes arrive so invalid streams fail fast.
    let sig_check_len = buf.len().min(PROXY_V2_SIG.len());
    if buf[..sig_check_len] != PROXY_V2_SIG[..sig_check_len] {
        return Err(ProxyV2Error::InvalidSignature);
    }
    if buf.len() < PROXY_V2_FIXED_HEADER_LEN {
        return Ok(None);
    }

    let ver_cmd = buf[12];
    let version = ver_cmd >> 4;
    if version != 2 {
        return Err(ProxyV2Error::UnsupportedVersion(version));
    }
    let command = ver_cmd & 0x0f;
    let fam_proto = buf[13];
    let payload_len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
    let total_len = PROXY_V2_FIXED_HEADER_LEN + payload_len;

    if buf.len() < total_len {
        return Ok(None);
    }

    let payload = &buf[PROXY_V2_FIXED_HEADER_LEN..total_len];
    match command {
        0x00 => Ok(Some((ProxyV2Header::Local, total_len))),
        0x01 => match fam_proto {
            // TCP over IPv4
            0x11 => {
                if payload.len() < 12 {
                    return Err(ProxyV2Error::InvalidAddressLength {
                        expected_min: 12,
                        actual: payload.len(),
                    });
                }
                let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
                let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
                let src_port = u16::from_be_bytes([payload[8], payload[9]]);
                let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
                Ok(Some((
                    ProxyV2Header::Proxy {
                        client_addr: SocketAddr::new(IpAddr::V4(src_ip), src_port),
                        dest_addr: SocketAddr::new(IpAddr::V4(dst_ip), dst_port),
                    },
                    total_len,
                )))
            }
            // TCP over IPv6
            0x21 => {
                if payload.len() < 36 {
                    return Err(ProxyV2Error::InvalidAddressLength {
                        expected_min: 36,
                        actual: payload.len(),
                    });
                }
                let src_octets: [u8; 16] = payload[0..16].try_into().unwrap();
                let dst_octets: [u8; 16] = payload[16..32].try_into().unwrap();
                let src_port = u16::from_be_bytes([payload[32], payload[33]]);
                let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
                Ok(Some((
                    ProxyV2Header::Proxy {
                        client_addr: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(src_octets)),
                            src_port,
                        ),
                        dest_addr: SocketAddr::new(
                            IpAddr::V6(Ipv6Addr::from(dst_octets)),
                            dst_port,
                        ),
                    },
                    total_len,
                )))
            }
            other => Err(ProxyV2Error::UnsupportedFamilyProtocol(other)),
        },
        other => Err(ProxyV2Error::InvalidCommand(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_ipv4_and_ipv6_with_tlvs_and_partial_reads() {
        let client_v4: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        let dest_v4: SocketAddr = "198.51.100.1:443".parse().unwrap();
        let tlv = [0x01, 0x00, 0x02, b'h', b'2']; // PP2_TYPE_ALPN "h2"
        let mut wire = encode_proxy_v2(client_v4, dest_v4, &tlv);
        wire.extend_from_slice(b"TLS_CLIENT_HELLO_BYTES");

        // Partial slices return None
        for i in 0..wire.len() - b"TLS_CLIENT_HELLO_BYTES".len() {
            assert_eq!(parse_proxy_v2(&wire[..i]), Ok(None));
        }

        let (hdr, consumed) = parse_proxy_v2(&wire).unwrap().unwrap();
        assert_eq!(
            hdr,
            ProxyV2Header::Proxy {
                client_addr: client_v4,
                dest_addr: dest_v4,
            }
        );
        assert_eq!(&wire[consumed..], b"TLS_CLIENT_HELLO_BYTES");

        // IPv6
        let client_v6: SocketAddr = "[2001:db8::99]:40000".parse().unwrap();
        let dest_v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let wire6 = encode_proxy_v2(client_v6, dest_v6, &[]);
        let (hdr6, consumed6) = parse_proxy_v2(&wire6).unwrap().unwrap();
        assert_eq!(consumed6, 16 + 36);
        assert_eq!(
            hdr6,
            ProxyV2Header::Proxy {
                client_addr: client_v6,
                dest_addr: dest_v6,
            }
        );
    }
}
