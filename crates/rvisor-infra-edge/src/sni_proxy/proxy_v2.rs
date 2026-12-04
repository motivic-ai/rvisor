use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

// ===========================================================================
// PROXY Protocol v2 Binary Header (HAProxy Spec)
// ===========================================================================

/// Exact 12-byte PROXY protocol v2 binary signature.
pub const PROXY_V2_SIGNATURE: [u8; 12] = [
    0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
];

/// PROXY v2 command byte values (low 4 bits of byte 12).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyV2Command {
    Local = 0x0,
    Proxy = 0x1,
}

/// Compliant HAProxy PROXY protocol v2 binary header carrying real client + destination addresses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyV2Header {
    pub command: ProxyV2Command,
    pub src_addr: Option<SocketAddr>,
    pub dst_addr: Option<SocketAddr>,
    /// Optional raw TLV bytes (e.g. `PP2_TYPE_AUTHORITY = 0x02`).
    pub tlvs: Vec<u8>,
}

/// Errors decoding a PROXY protocol v2 binary header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyV2Error {
    BufferTooShort,
    InvalidSignature,
    UnsupportedVersion(u8),
    InvalidCommand(u8),
    UnsupportedFamilyProtocol(u8),
    InvalidAddressLength,
    MismatchedAddressFamilies,
}

/// PROXY protocol v2 TLV type for SNI / authority hostname (`PP2_TYPE_AUTHORITY`).
pub const PP2_TYPE_AUTHORITY: u8 = 0x02;

impl ProxyV2Header {
    /// Construct a `PROXY` v2 header for a proxied TCP connection.
    pub fn proxy(src_addr: SocketAddr, dst_addr: SocketAddr) -> Result<Self, ProxyV2Error> {
        if src_addr.is_ipv4() != dst_addr.is_ipv4() {
            return Err(ProxyV2Error::MismatchedAddressFamilies);
        }
        Ok(Self {
            command: ProxyV2Command::Proxy,
            src_addr: Some(src_addr),
            dst_addr: Some(dst_addr),
            tlvs: Vec::new(),
        })
    }

    /// Append a `PP2_TYPE_AUTHORITY` (`0x02`) TLV carrying the SNI / authority hostname.
    pub fn with_authority(mut self, hostname: &str) -> Self {
        let bytes = hostname.as_bytes();
        if bytes.len() <= u16::MAX as usize {
            self.tlvs.push(PP2_TYPE_AUTHORITY);
            self.tlvs
                .extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            self.tlvs.extend_from_slice(bytes);
        }
        self
    }

    /// Extract the first `PP2_TYPE_AUTHORITY` (`0x02`) TLV hostname, if present and valid UTF-8.
    pub fn authority(&self) -> Option<&str> {
        let mut pos = 0usize;
        while pos + 3 <= self.tlvs.len() {
            let tlv_type = self.tlvs[pos];
            let tlv_len = u16::from_be_bytes([self.tlvs[pos + 1], self.tlvs[pos + 2]]) as usize;
            pos += 3;
            if pos + tlv_len > self.tlvs.len() {
                return None;
            }
            if tlv_type == PP2_TYPE_AUTHORITY {
                return std::str::from_utf8(&self.tlvs[pos..pos + tlv_len]).ok();
            }
            pos += tlv_len;
        }
        None
    }

    /// Read and decode one PROXY protocol v2 header directly from a `Read` stream,
    /// returning the header and total consumed byte length.
    pub fn read_from<R: Read>(reader: &mut R) -> io::Result<Self> {
        let mut fixed = [0u8; 16];
        reader.read_exact(&mut fixed)?;
        if fixed[0..12] != PROXY_V2_SIGNATURE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PROXY v2 signature",
            ));
        }
        let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
        let mut full = Vec::with_capacity(16 + payload_len);
        full.extend_from_slice(&fixed);
        if payload_len > 0 {
            let mut payload = vec![0u8; payload_len];
            reader.read_exact(&mut payload)?;
            full.extend_from_slice(&payload);
        }
        Self::decode(&full)
            .map(|(hdr, _)| hdr)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("PROXY v2: {e:?}")))
    }

    /// Encode into compliant PROXY protocol v2 binary bytes.
    pub fn encode(&self) -> Vec<u8> {
        let ver_cmd = 0x20u8 | (self.command as u8);
        let (fam_proto, addr_bytes): (u8, Vec<u8>) = match (self.src_addr, self.dst_addr) {
            (Some(SocketAddr::V4(src)), Some(SocketAddr::V4(dst))) => {
                let mut b = Vec::with_capacity(12);
                b.extend_from_slice(&src.ip().octets());
                b.extend_from_slice(&dst.ip().octets());
                b.extend_from_slice(&src.port().to_be_bytes());
                b.extend_from_slice(&dst.port().to_be_bytes());
                (0x11, b) // AF_INET | STREAM
            }
            (Some(SocketAddr::V6(src)), Some(SocketAddr::V6(dst))) => {
                let mut b = Vec::with_capacity(36);
                b.extend_from_slice(&src.ip().octets());
                b.extend_from_slice(&dst.ip().octets());
                b.extend_from_slice(&src.port().to_be_bytes());
                b.extend_from_slice(&dst.port().to_be_bytes());
                (0x21, b) // AF_INET6 | STREAM
            }
            _ => (0x00, Vec::new()),
        };

        let payload_len = (addr_bytes.len() + self.tlvs.len()) as u16;
        let mut out = Vec::with_capacity(16 + payload_len as usize);
        out.extend_from_slice(&PROXY_V2_SIGNATURE);
        out.push(ver_cmd);
        out.push(fam_proto);
        out.extend_from_slice(&payload_len.to_be_bytes());
        out.extend_from_slice(&addr_bytes);
        out.extend_from_slice(&self.tlvs);
        out
    }

    /// Decode a PROXY protocol v2 binary header from `buf`, returning `(header, total_header_bytes)`.
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), ProxyV2Error> {
        if buf.len() < 16 {
            return Err(ProxyV2Error::BufferTooShort);
        }
        if buf[0..12] != PROXY_V2_SIGNATURE {
            return Err(ProxyV2Error::InvalidSignature);
        }
        let ver = buf[12] >> 4;
        if ver != 0x2 {
            return Err(ProxyV2Error::UnsupportedVersion(ver));
        }
        let command = match buf[12] & 0x0f {
            0x0 => ProxyV2Command::Local,
            0x1 => ProxyV2Command::Proxy,
            other => return Err(ProxyV2Error::InvalidCommand(other)),
        };
        let fam_proto = buf[13];
        let payload_len = u16::from_be_bytes([buf[14], buf[15]]) as usize;
        let total_len = 16 + payload_len;
        if buf.len() < total_len {
            return Err(ProxyV2Error::BufferTooShort);
        }
        let payload = &buf[16..total_len];

        let (src_addr, dst_addr, addr_consumed) = match fam_proto {
            0x00 => (None, None, 0usize),
            0x11 => {
                if payload.len() < 12 {
                    return Err(ProxyV2Error::InvalidAddressLength);
                }
                let src_ip = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
                let dst_ip = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
                let src_port = u16::from_be_bytes([payload[8], payload[9]]);
                let dst_port = u16::from_be_bytes([payload[10], payload[11]]);
                (
                    Some(SocketAddr::new(IpAddr::V4(src_ip), src_port)),
                    Some(SocketAddr::new(IpAddr::V4(dst_ip), dst_port)),
                    12,
                )
            }
            0x21 => {
                if payload.len() < 36 {
                    return Err(ProxyV2Error::InvalidAddressLength);
                }
                let src_octets: [u8; 16] = payload[0..16].try_into().unwrap();
                let dst_octets: [u8; 16] = payload[16..32].try_into().unwrap();
                let src_port = u16::from_be_bytes([payload[32], payload[33]]);
                let dst_port = u16::from_be_bytes([payload[34], payload[35]]);
                (
                    Some(SocketAddr::new(
                        IpAddr::V6(Ipv6Addr::from(src_octets)),
                        src_port,
                    )),
                    Some(SocketAddr::new(
                        IpAddr::V6(Ipv6Addr::from(dst_octets)),
                        dst_port,
                    )),
                    36,
                )
            }
            other => return Err(ProxyV2Error::UnsupportedFamilyProtocol(other)),
        };

        let tlvs = payload[addr_consumed..].to_vec();
        Ok((
            Self {
                command,
                src_addr,
                dst_addr,
                tlvs,
            },
            total_len,
        ))
    }
}
