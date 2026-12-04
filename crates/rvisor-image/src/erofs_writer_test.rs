use super::*;

#[test]
fn dots_sort_among_the_names_by_byte() {
    let children: BTreeMap<Vec<u8>, usize> = [&b"!"[..], b"-", b".a", b"a"]
        .iter()
        .enumerate()
        .map(|(i, name)| (name.to_vec(), i + 2))
        .collect();
    let names: Vec<&[u8]> = dir_entries(&children, 0, 1)
        .iter()
        .map(|&(name, _)| name)
        .collect();
    assert_eq!(names, [&b"!"[..], b"-", b".", b"..", b".a", b"a"]);
}

#[test]
fn a_directory_block_takes_what_fits_and_the_last_one_ends_in_a_zero() {
    // 27 bytes for `.` and `..`, then 20 a name: 203 names fill 4087 bytes, the next starts
    // a block.
    let lens = |n: usize| [1usize, 2].into_iter().chain(std::iter::repeat_n(8, n));
    assert_eq!(dir_blocks(lens(0)), [(2, 28)]);
    assert_eq!(dir_size(&dir_blocks(lens(0)), b"/").unwrap(), 28);
    assert_eq!(dir_blocks(lens(203)), [(205, 4088)]);
    assert_eq!(dir_blocks(lens(204)), [(205, 4087), (1, 21)]);
    assert_eq!(dir_size(&dir_blocks(lens(204)), b"/").unwrap(), 4096 + 21);
    // A last block that is exactly full has no room for the zero and needs none.
    let full = [1usize, 2, 17]
        .into_iter()
        .chain(std::iter::repeat_n(8, 202));
    let blocks = dir_blocks(full);
    assert_eq!(blocks, [(205, 4096)]);
    assert_eq!(dir_size(&blocks, b"/").unwrap(), 4096);
}

#[test]
fn directory_packing_stops_at_the_kernels_32_bit_size_limit() {
    // Sixteen 244-byte names fill a block. Vary only the last name in the last block.
    let pack = |last| {
        let lens = std::iter::repeat_n(244, (1 << 24) - 1).chain([last]);
        dir_size(&dir_blocks(lens), b"many")
    };
    assert_eq!(pack(242).unwrap(), u64::from(u32::MAX));
    assert!(matches!(pack(243), Err(ImageError::InvalidFormat(m)) if m.contains("many")));
}

#[test]
fn a_name_count_past_u32_is_refused() {
    assert_eq!(add_name(u32::MAX - 1).unwrap(), u32::MAX);
    assert!(matches!(
        add_name(u32::MAX),
        Err(ImageError::InvalidFormat(_))
    ));
}

#[test]
fn directory_bytes_name_each_entry_from_its_blocks_start() {
    let children: BTreeMap<Vec<u8>, usize> = (0..300usize)
        .map(|i| (format!("f{i:07}").into_bytes(), i + 1))
        .collect();
    let entries = dir_entries(&children, 0, 0);
    let kinds = vec![InodeKind::Directory]
        .into_iter()
        .chain(std::iter::repeat_n(InodeKind::Regular, 300))
        .collect::<Vec<_>>();
    let nid_of: Vec<u64> = (0..301).map(|i| 1000 + i).collect();
    let bytes = dir_bytes(&entries, &kinds, &nid_of);
    // 205 entries in the first block (4087 bytes, padded), 97 in the second and a zero.
    assert_eq!(bytes.len(), 4096 + 97 * 20 + 1);
    assert!(bytes[4087..4096].iter().all(|&b| b == 0));
    let second = &bytes[4096..];
    assert_eq!(u16::from_le_bytes([second[8], second[9]]) as usize, 97 * 12);
    assert_eq!(&second[97 * 12..97 * 12 + 8], b"f0000203");
    assert_eq!(u64::from_le_bytes(second[..8].try_into().unwrap()), 1204);
    assert_eq!(second[10], 1);
    assert_eq!(*second.last().unwrap(), 0);
    // `.` and `..` lead the first block and are directories.
    assert_eq!(&bytes[205 * 12..205 * 12 + 3], b"...");
    assert_eq!((bytes[10], bytes[22]), (2, 2));
}

#[test]
fn an_inode_stays_in_a_block_and_its_tail_ends_where_its_attributes_do() {
    // No tail: the next slot.
    assert_eq!(place(4096 + 70, 0, 0), (4096 + 96, false));
    // Sixty-four bytes do not fit the last slot of a block.
    assert_eq!(place(8192 - 32, 0, 0), (8192, false));
    // A tail that fits follows the inode; one that only fits a fresh block starts it.
    assert_eq!(place(4096, 0, 4032), (4096, true));
    assert_eq!(place(4096 + 64, 0, 4032), (8192, true));
    // One that fits no block goes outside, and the inode stays where it was.
    assert_eq!(place(4096 + 64, 0, 4033), (4096 + 64, false));
    // Attributes that end on a block's last byte leave the next block whole for the tail.
    assert_eq!(place(4096, 4032, 4096 - 1), (4096, true));
    assert_eq!(place(4096, 4032 + 4, 4096 - 1), (4096, false));
}

#[test]
fn attributes_take_a_prefix_index_and_align_to_four_bytes() {
    assert_eq!(xattr_index(b"user.a"), Some((1, &b"a"[..])));
    assert_eq!(xattr_index(b"system.posix_acl_access"), Some((2, &b""[..])));
    assert_eq!(
        xattr_index(b"system.posix_acl_default"),
        Some((3, &b""[..]))
    );
    assert_eq!(
        xattr_index(b"trusted.overlay.opaque"),
        Some((4, &b"overlay.opaque"[..]))
    );
    assert_eq!(
        xattr_index(b"security.capability"),
        Some((6, &b"capability"[..]))
    );
    assert_eq!(xattr_index(b"system.other"), None);

    assert!(encode_xattrs(&[]).unwrap().is_empty());
    let body = encode_xattrs(&[
        ImageXattr::new(&b"user.ab"[..], &b"xyz"[..]),
        ImageXattr::new(&b"security.capability"[..], &b"1234"[..]),
    ])
    .unwrap();
    let mut expected = vec![0u8; 12];
    expected.extend_from_slice(&[2, 1, 3, 0]);
    expected.extend_from_slice(b"abxyz\0\0\0");
    expected.extend_from_slice(&[10, 6, 4, 0]);
    expected.extend_from_slice(b"capability1234\0\0");
    assert_eq!(body, expected);
    assert_eq!(xattr_icount(body.len()), 1 + (12 + 20) / 4);
    assert_eq!(xattr_icount(0), 0);

    let long = ImageXattr::new(&b"user.a"[..], vec![0u8; 65536]);
    assert!(encode_xattrs(&[long]).is_err());
}

#[test]
fn device_numbers_take_the_kernels_new_encoding() {
    assert_eq!(encode_dev(1, 3), 0x103);
    assert_eq!(encode_dev(259, 0x12345), 0x1231_0345);
}

#[test]
fn the_superblock_checksum_is_the_kernels() {
    let params = ErofsParams {
        uuid: [7; 16],
        time: 1_700_000_000,
    };
    let block = superblock(&params, 128, 3, 9);
    let mut zeroed = block[SUPER_OFFSET..].to_vec();
    let stored = u32::from_le_bytes(zeroed[4..8].try_into().unwrap());
    zeroed[4..8].fill(0);
    // Bit by bit: the register starts all ones and is not inverted at the end.
    let mut crc = !0u32;
    for byte in zeroed {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & 0u32.wrapping_sub(crc & 1));
        }
    }
    assert_eq!(stored, crc);
    assert_eq!(&block[SUPER_OFFSET..SUPER_OFFSET + 4], &MAGIC.to_le_bytes());
    assert_eq!(block[SUPER_OFFSET + 12], 12);
    assert_eq!(
        &block[SUPER_OFFSET + 14..SUPER_OFFSET + 16],
        &128u16.to_le_bytes()
    );
}
