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

/// Encode `input` into standard RFC 4648 padded Base64.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    rvisor_common::base64::encode_std(input)
}

/// Strictly decode standard RFC 4648 padded Base64 (rejecting non-canonical trailing bits).
pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    rvisor_common::base64::decode_std(input).map_err(|err| match err {
        rvisor_common::base64::Base64Error::InvalidLength(_) => {
            "base64 length is not a multiple of 4".to_owned()
        }
        rvisor_common::base64::Base64Error::InvalidChar { .. }
        | rvisor_common::base64::Base64Error::InvalidPadding => {
            "invalid base64 character".to_owned()
        }
        rvisor_common::base64::Base64Error::NonCanonicalTrailingBits => {
            "non-canonical base64 padding bits".to_owned()
        }
    })
}
