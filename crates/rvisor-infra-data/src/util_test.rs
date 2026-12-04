use super::*;

fn crc32c_reference(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[test]
fn crc32c_matches_castagnoli_vector_and_reference() {
    // Standard RFC 3720 / Castagnoli check value for ASCII "123456789".
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);

    // Deterministic PRNG buffers across all tail lengths 0..=64 plus 4 KiB + unaligned chunks.
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let mut buf = Vec::with_capacity(4109);
    for _ in 0..4109 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        buf.push((state & 0xFF) as u8);
    }

    for len in (0usize..=65).chain([127, 128, 255, 1024, 4096, 4109]) {
        let slice = &buf[..len];
        assert_eq!(
            crc32c(slice),
            crc32c_reference(0, slice),
            "mismatch at length {len}"
        );
    }

    // Incremental multi-chunk update MUST match single-shot CRC32C.
    let mut inc = 0u32;
    let mut off = 0usize;
    for step in [3usize, 11, 8, 17, 64, 513, 1024, 2469] {
        let end = (off + step).min(buf.len());
        inc = crc32c_update(inc, &buf[off..end]);
        off = end;
    }
    assert_eq!(inc, crc32c(&buf));
    assert_eq!(inc, crc32c_reference(0, &buf));
}

fn rfc3720_known_answers() -> Vec<(Vec<u8>, u32)> {
    vec![
        (Vec::new(), 0),
        (b"123456789".to_vec(), 0xE306_9283),
        (vec![0; 32], 0x8A91_36AA),
        (vec![0xFF; 32], 0x62A8_AB43),
        ((0..32).collect(), 0x46DD_794E),
        ((0..32).rev().collect(), 0x113F_DB5C),
    ]
}

#[test]
fn crc32c_passes_rfc3720_known_answers() {
    for (data, want) in rfc3720_known_answers() {
        assert_eq!(crc32c(&data), want, "{data:?}");
        assert_eq!(crc32c_update(0, &data), want, "{data:?}");
    }
}
