use super::*;

const URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn alphabet_index(b: u8) -> u8 {
    URL_ALPHABET
        .iter()
        .position(|&c| c == b)
        .expect("byte must be in URL-safe base64 alphabet") as u8
}

#[test]
fn round_trip_all_lengths_and_url_safe_alphabet() {
    assert_eq!(encode(b""), "");
    assert_eq!(decode("").unwrap(), b"");
    // Bytes 0xfb, 0xff, 0xfe exercise `-` (62) and `_` (63) instead of `+`/`/`.
    let special = [0xfb, 0xff, 0xfe, 0xfb, 0xef];
    let enc = encode(&special);
    assert!(enc.contains('-'));
    assert!(enc.contains('_'));
    assert!(!enc.contains('+'));
    assert!(!enc.contains('/'));
    assert!(!enc.contains('='));
    assert_eq!(decode(&enc).unwrap(), special);

    for len in 0..=64 {
        let input: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37)).collect();
        let encoded = encode(&input);
        assert_eq!(encoded.len(), encoded_len(len));
        assert!(!encoded.contains('='));
        assert_eq!(decode(&encoded).unwrap(), input);
        assert_eq!(decode_bounded(&encoded, len).unwrap(), input);
    }

    let all_bytes: Vec<u8> = (0..=255u8).collect();
    let enc_all = encode(&all_bytes);
    assert_eq!(enc_all.len(), encoded_len(256));
    assert_eq!(decode(&enc_all).unwrap(), all_bytes);
}

#[test]
fn strict_canonical_form_rejections() {
    // Length mod 4 == 1
    assert_eq!(decode("A"), Err(Base64UrlError::InvalidLength));
    assert_eq!(decode("AAAAA"), Err(Base64UrlError::InvalidLength));

    // Padding, standard alphabet `+`/`/`, whitespace
    let valid = encode(b"hello");
    assert_eq!(
        decode(&format!("{valid}=")),
        Err(Base64UrlError::InvalidByte(b'='))
    );
    assert_eq!(decode("AAAA+AAA"), Err(Base64UrlError::InvalidByte(b'+')));
    assert_eq!(decode("AAAA/AAA"), Err(Base64UrlError::InvalidByte(b'/')));
    assert_eq!(decode("AAAA AAA"), Err(Base64UrlError::InvalidByte(b' ')));

    // Non-zero trailing bits when rem == 2 (1 byte -> 2 chars, 4 unused low bits)
    let enc1 = encode(&[0x40]).into_bytes();
    let base_val = alphabet_index(enc1[1]);
    for bit in [0x01u8, 0x02, 0x04, 0x08] {
        let mut tampered = enc1.clone();
        tampered[1] = URL_ALPHABET[(base_val | bit) as usize];
        assert_eq!(
            decode(std::str::from_utf8(&tampered).unwrap()),
            Err(Base64UrlError::NonCanonicalTrailingBits)
        );
    }

    // Non-zero trailing bits when rem == 3 (2 bytes -> 3 chars, 2 unused low bits)
    let enc2 = encode(&[0x40, 0x00]).into_bytes();
    let base_val = alphabet_index(enc2[2]);
    for bit in [0x01u8, 0x02] {
        let mut tampered = enc2.clone();
        tampered[2] = URL_ALPHABET[(base_val | bit) as usize];
        assert_eq!(
            decode(std::str::from_utf8(&tampered).unwrap()),
            Err(Base64UrlError::NonCanonicalTrailingBits)
        );
    }
}

#[test]
fn decode_bounded_enforces_limit_before_allocating() {
    let payload = [0xABu8; 16];
    let encoded = encode(&payload);
    assert_eq!(decode_bounded(&encoded, 16).unwrap(), payload);
    assert_eq!(decode_bounded(&encoded, 15), Err(Base64UrlError::TooLarge));
    assert_eq!(decode_bounded("A", 0), Err(Base64UrlError::InvalidLength));
}
