//! TLS ClientHello SNI & HTTP/1.x Host header parsers.

use super::rules::normalize_domain;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseOutcome {
    Found(String),
    NeedMoreBytes,
    Invalid,
}

pub(super) fn inspect_first_flight(
    data: &[u8],
    dst_port: u16,
    allow_http_port_80: bool,
    base_seq_locked: bool,
) -> ParseOutcome {
    if data.is_empty() {
        return ParseOutcome::NeedMoreBytes;
    }

    // TLS Handshake record starts with content type 0x16.
    if data[0] == 0x16 {
        return extract_tls_sni(data);
    }

    // Optional plain HTTP/1.x on port 80 with Host header check.
    if dst_port == 80 && allow_http_port_80 {
        return extract_http_host(data);
    }

    // If base_seq wasn't locked by SYN and we only have a couple of bytes,
    // wait briefly in case byte 0 arrived out-of-order.
    if !base_seq_locked && data.len() < 5 {
        return ParseOutcome::NeedMoreBytes;
    }

    ParseOutcome::Invalid
}

/// Parse a TLS ClientHello (across one or more TLS handshake records) and extract
/// the RFC 6066 `server_name` (`host_name`) extension.
pub fn extract_tls_sni(data: &[u8]) -> ParseOutcome {
    if data.len() < 5 {
        return if data[0] == 0x16 {
            ParseOutcome::NeedMoreBytes
        } else {
            ParseOutcome::Invalid
        };
    }

    // Reassemble handshake stream across one or more consecutive TLS 0x16 records.
    let mut handshake = Vec::new();
    let mut off = 0usize;
    let mut need_more_record_bytes = false;

    while off < data.len() {
        if data.len() - off < 5 {
            need_more_record_bytes = true;
            break;
        }
        let content_type = data[off];
        let major = data[off + 1];
        let minor = data[off + 2];
        if content_type != 0x16 || major != 0x03 || minor > 0x04 {
            if handshake.is_empty() {
                return ParseOutcome::Invalid;
            }
            break;
        }
        let rec_len = u16::from_be_bytes([data[off + 3], data[off + 4]]) as usize;
        if rec_len == 0 || rec_len > 16_384 {
            return ParseOutcome::Invalid;
        }
        let avail = (data.len() - (off + 5)).min(rec_len);
        handshake.extend_from_slice(&data[off + 5..off + 5 + avail]);
        if avail < rec_len {
            need_more_record_bytes = true;
            break;
        }
        off += 5 + rec_len;

        // Check if we already have the full ClientHello handshake message.
        if handshake.len() >= 4 {
            let hs_len = ((handshake[1] as usize) << 16)
                | ((handshake[2] as usize) << 8)
                | (handshake[3] as usize);
            if handshake.len() >= 4 + hs_len {
                break;
            }
        }
    }

    if handshake.len() < 4 {
        return ParseOutcome::NeedMoreBytes;
    }
    if handshake[0] != 0x01 {
        // Not a ClientHello
        return ParseOutcome::Invalid;
    }
    let hs_len =
        ((handshake[1] as usize) << 16) | ((handshake[2] as usize) << 8) | (handshake[3] as usize);
    let total_hs = 4 + hs_len;

    // Parse ClientHello fields progressively so even huge ClientHellos can yield
    // SNI as soon as the SNI extension is present in the contiguous prefix.
    let body = &handshake[4..handshake.len().min(total_hs)];
    let is_complete = handshake.len() >= total_hs && !need_more_record_bytes;

    // client_version (2) + random (32) = 34 bytes
    let mut pos = 34usize;
    if body.len() < pos + 1 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // session_id
    let sid_len = body[pos] as usize;
    pos += 1 + sid_len;
    if body.len() < pos + 2 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // cipher_suites
    let cs_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2 + cs_len;
    if body.len() < pos + 1 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // compression_methods
    let comp_len = body[pos] as usize;
    pos += 1 + comp_len;
    if body.len() < pos + 2 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // extensions
    let ext_total = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    let ext_end = pos + ext_total;

    while pos < ext_end {
        if body.len() < pos + 4 {
            return if is_complete {
                ParseOutcome::Invalid
            } else {
                ParseOutcome::NeedMoreBytes
            };
        }
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if body.len() < pos + ext_len {
            return if is_complete {
                ParseOutcome::Invalid
            } else {
                ParseOutcome::NeedMoreBytes
            };
        }
        let ext_data = &body[pos..pos + ext_len];
        pos += ext_len;

        if ext_type == 0x0000 {
            return parse_sni_extension(ext_data);
        }
    }

    if is_complete {
        ParseOutcome::Invalid
    } else {
        ParseOutcome::NeedMoreBytes
    }
}

fn parse_sni_extension(ext: &[u8]) -> ParseOutcome {
    if ext.len() < 2 {
        return ParseOutcome::Invalid;
    }
    let list_len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
    if 2 + list_len > ext.len() {
        return ParseOutcome::Invalid;
    }
    let mut pos = 2usize;
    let end = 2 + list_len;
    while pos + 3 <= end {
        let name_type = ext[pos];
        let name_len = u16::from_be_bytes([ext[pos + 1], ext[pos + 2]]) as usize;
        pos += 3;
        if pos + name_len > end {
            return ParseOutcome::Invalid;
        }
        if name_type == 0x00 {
            let Ok(name) = core::str::from_utf8(&ext[pos..pos + name_len]) else {
                return ParseOutcome::Invalid;
            };
            if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
                return ParseOutcome::Invalid;
            }
            return ParseOutcome::Found(normalize_domain(name));
        }
        pos += name_len;
    }
    ParseOutcome::Invalid
}

/// Extract the `Host:` header from an HTTP/1.x request head (rejecting missing or
/// conflicting duplicate `Host:` headers).
pub fn extract_http_host(data: &[u8]) -> ParseOutcome {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"HEAD ",
        b"DELETE ",
        b"PATCH ",
        b"OPTIONS ",
    ];

    let matches_any_method = METHODS.iter().any(|m| {
        if data.len() >= m.len() {
            data.starts_with(m)
        } else {
            m.starts_with(data)
        }
    });
    if !matches_any_method {
        return ParseOutcome::Invalid;
    }

    let Some(header_end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
        return ParseOutcome::NeedMoreBytes;
    };

    let Ok(head_str) = core::str::from_utf8(&data[..header_end]) else {
        return ParseOutcome::Invalid;
    };

    let mut found_host: Option<String> = None;
    for line in head_str.split("\r\n").skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("host")
        {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return ParseOutcome::Invalid;
            }
            // Strip optional `:port` (handling IPv6 bracketed literals safely)
            let host_only = if trimmed.starts_with('[') {
                trimmed
            } else {
                trimmed.split_once(':').map(|(h, _)| h).unwrap_or(trimmed)
            };
            let norm = normalize_domain(host_only);
            if let Some(prev) = &found_host {
                if *prev != norm {
                    return ParseOutcome::Invalid;
                }
            } else {
                found_host = Some(norm);
            }
        }
    }

    match found_host {
        Some(h) if !h.is_empty() => ParseOutcome::Found(h),
        _ => ParseOutcome::Invalid,
    }
}

/// Build a synthetic TLS 1.3 ClientHello containing a large post-quantum key_share
/// padding extension plus the given `sni` hostname (useful for tests & benchmarks).
pub fn build_tls_client_hello(sni: &str, key_share_padding_bytes: usize) -> Vec<u8> {
    let mut exts = Vec::new();

    // Put a post-quantum key_share extension (type 0x0033) BEFORE SNI so the SNI
    // sits well past the first TCP segment (like X25519MLKEM768 = 1216+ bytes)!
    if key_share_padding_bytes > 0 {
        exts.extend_from_slice(&0x0033u16.to_be_bytes());
        exts.extend_from_slice(&(key_share_padding_bytes as u16).to_be_bytes());
        exts.resize(exts.len() + key_share_padding_bytes, 0x5A);
    }

    // SNI extension (type 0x0000)
    if !sni.is_empty() {
        let name_bytes = sni.as_bytes();
        let entry_len = 1 + 2 + name_bytes.len();
        let ext_len = 2 + entry_len;
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&(ext_len as u16).to_be_bytes());
        exts.extend_from_slice(&(entry_len as u16).to_be_bytes());
        exts.push(0x00); // host_name
        exts.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
        exts.extend_from_slice(name_bytes);
    }

    // ClientHello body
    let mut ch = Vec::new();
    ch.extend_from_slice(&[0x03, 0x03]); // TLS 1.2 legacy version
    ch.extend_from_slice(&[0x11u8; 32]); // random
    ch.push(32); // session_id_len
    ch.extend_from_slice(&[0x22u8; 32]); // session_id
    ch.extend_from_slice(&4u16.to_be_bytes()); // cipher_suites len
    ch.extend_from_slice(&[0x13, 0x01, 0x13, 0x02]); // TLS_AES_128/256_GCM
    ch.push(1); // compression methods len
    ch.push(0); // null compression
    ch.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    ch.extend_from_slice(&exts);

    // Handshake header
    let mut hs = Vec::with_capacity(4 + ch.len());
    hs.push(0x01); // ClientHello
    let hl = ch.len();
    hs.push(((hl >> 16) & 0xff) as u8);
    hs.push(((hl >> 8) & 0xff) as u8);
    hs.push((hl & 0xff) as u8);
    hs.extend_from_slice(&ch);

    // TLS record header
    let mut rec = Vec::with_capacity(5 + hs.len());
    rec.push(0x16); // Handshake
    rec.extend_from_slice(&[0x03, 0x01]); // TLS 1.0 record layer version
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}
