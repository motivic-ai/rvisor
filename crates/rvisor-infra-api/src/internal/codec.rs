/// Strictly decode RFC 3986 `%XX` percent-encoding into valid UTF-8.
pub(crate) fn percent_decode_query(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(&hi) = bytes.get(i + 1) else {
                return Err("truncated percent-encoding in query parameter".to_owned());
            };
            let Some(&lo) = bytes.get(i + 2) else {
                return Err("truncated percent-encoding in query parameter".to_owned());
            };
            let h = decode_hex_nibble(hi)
                .ok_or_else(|| "invalid hex digit in percent-encoded query parameter".to_owned())?;
            let l = decode_hex_nibble(lo)
                .ok_or_else(|| "invalid hex digit in percent-encoded query parameter".to_owned())?;
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| "percent-decoded query parameter is not valid UTF-8".to_owned())
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` into standard RFC 4648 padded Base64.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strictly decode standard RFC 4648 padded Base64 (rejecting non-canonical trailing bits).
pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 length is not a multiple of 4".to_owned());
    }

    let decode_val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let num_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == num_chunks;
        let v0 = decode_val(chunk[0]).ok_or_else(|| "invalid base64 character".to_owned())?;
        let v1 = decode_val(chunk[1]).ok_or_else(|| "invalid base64 character".to_owned())?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (v1 & 0x0f) != 0 {
                    return Err("non-canonical base64 padding bits".to_owned());
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            }
            (c2, b'=') if is_last => {
                let v2 = decode_val(c2).ok_or_else(|| "invalid base64 character".to_owned())?;
                if (v2 & 0x03) != 0 {
                    return Err("non-canonical base64 padding bits".to_owned());
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            }
            (c2, c3) => {
                let v2 = decode_val(c2).ok_or_else(|| "invalid base64 character".to_owned())?;
                let v3 = decode_val(c3).ok_or_else(|| "invalid base64 character".to_owned())?;
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }

    Ok(out)
}
