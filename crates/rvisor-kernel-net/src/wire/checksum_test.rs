use super::*;

fn reference_rfc1071(data: &[u8]) -> u16 {
    let mut sum = 0u64;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u64;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u64) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[test]
fn fast_64bit_checksum_matches_reference_all_lengths_and_splits() {
    let buf: Vec<u8> = (0..520u32)
        .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8)
        .collect();
    for len in 0..=buf.len() {
        let expected = reference_rfc1071(&buf[..len]);
        let mut acc = ChecksumAccum::new();
        acc.add_slice(&buf[..len]);
        assert_eq!(acc.finalize(), expected, "mismatch at len={len}");
    }

    // Odd scatter-gather splits across arbitrary chunk boundaries.
    for split1 in [0, 1, 3, 7, 15, 31, 63, 127] {
        for split2 in [split1, split1 + 1, split1 + 5, split1 + 33, 200] {
            let mut acc = ChecksumAccum::new();
            acc.add_slice(&buf[..split1]);
            acc.add_slice(&buf[split1..split2]);
            acc.add_slice(&buf[split2..]);
            assert_eq!(
                acc.finalize(),
                reference_rfc1071(&buf),
                "split mismatch ({split1}, {split2})"
            );
        }
    }

    // All-0xFF edge case.
    let ff = vec![0xffu8; 4097];
    let mut acc = ChecksumAccum::new();
    acc.add_slice(&ff);
    assert_eq!(acc.finalize(), reference_rfc1071(&ff));
}

#[test]
fn rfc1624_incremental_update_matches_recomputation() {
    let mut hdr = [
        0x45, 0x00, 0x00, 0x3c, 0x1c, 0x46, 0x40, 0x00, 0x40, 0x06, 0x00, 0x00, 100, 64, 0, 2, 1,
        1, 1, 1,
    ];
    let c0 = ipv4_header_checksum(&hdr);
    hdr[10..12].copy_from_slice(&c0.to_be_bytes());
    assert_eq!(ipv4_header_checksum(&hdr), 0);

    let old_ip = u32::from_be_bytes([100, 64, 0, 2]);
    let new_ip = u32::from_be_bytes([198, 51, 100, 42]);
    let c1 = rfc1624_update_u32(c0, old_ip, new_ip);
    hdr[12..16].copy_from_slice(&new_ip.to_be_bytes());
    hdr[10..12].copy_from_slice(&c1.to_be_bytes());
    assert_eq!(ipv4_header_checksum(&hdr), 0);
}
