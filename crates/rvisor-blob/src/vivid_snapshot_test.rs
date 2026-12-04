use super::*;
use crate::{hash_data, hash_index};

fn example() -> VividSnapshotIndex {
    VividSnapshotIndex {
        state_blob: hash_data(b"state"),
        state_bytes: 17,
        ram_root: hash_index(b"ram"),
        ram_bytes: 32 * 1024,
        host_page_size: 16 * 1024,
        disks: vec![
            SnapshotDisk {
                root: hash_index(b"a"),
                bytes: 4096,
            },
            SnapshotDisk {
                root: hash_index(b"b"),
                bytes: 8192,
            },
        ],
        arch: HostArch::X86_64,
        created_unix_ms: 1796000000123,
        parent_snapshot: Some(hash_index(b"parent")),
    }
}

#[test]
fn ordered_snapshot_refs_pin_state_ram_and_each_disk_without_pinning_parent() {
    let mut index = example();
    index.disks.push(index.disks[0]);
    for arch in [HostArch::X86_64, HostArch::Arm64] {
        index.arch = arch;
        for parent in [example().parent_snapshot, None] {
            index.parent_snapshot = parent;
            let wire = index.to_envelope().unwrap().encode().unwrap();
            assert_eq!(
                IndexEnvelope::parse_refs(&wire).unwrap(),
                (
                    IndexKind::VividSnapshot,
                    vec![
                        index.state_blob,
                        index.ram_root,
                        index.disks[0].root,
                        index.disks[1].root,
                        index.disks[0].root
                    ]
                )
            );
            assert_eq!(
                VividSnapshotIndex::from_envelope(&IndexEnvelope::decode(&wire).unwrap()).unwrap(),
                index
            );
        }
    }
    index.disks.clear();
    let env = index.to_envelope().unwrap();
    assert_eq!(env.refs, [index.state_blob, index.ram_root]);
    assert_eq!(VividSnapshotIndex::from_envelope(&env).unwrap(), index);
}

#[test]
fn rejects_malformed_snapshot_header_refs_parent_and_disk_table() {
    let env = example().to_envelope().unwrap();
    let reject = |env: &IndexEnvelope| assert!(VividSnapshotIndex::from_envelope(env).is_err());
    for (off, value) in [
        (0, b'!'),
        (4, 2),
        (6, 0xff),
        (7, 2),
        (16, 3),
        (32, 1),
        (40, 0xff),
        (73, 1),
    ] {
        let mut bad = env.clone();
        bad.payload[off] = value;
        reject(&bad);
    }
    for page in [0u64, 3, 2048, 65536] {
        let mut bad = env.clone();
        bad.payload[16..24].copy_from_slice(&page.to_le_bytes());
        reject(&bad);
    }
    let mut bad = env.clone();
    bad.payload[40..73].fill(0);
    reject(&bad);
    let mut bad = env.clone();
    bad.kind = IndexKind::Manifest;
    reject(&bad);
    for len in 0..env.payload.len() {
        let mut bad = env.clone();
        bad.payload.truncate(len);
        reject(&bad);
    }
    for extra in [1, 8] {
        let mut bad = env.clone();
        bad.payload.resize(bad.payload.len() + extra, 0);
        reject(&bad);
    }
    for pos in 0..env.refs.len() {
        let mut bad = env.clone();
        bad.refs[pos] = BlobId::ZERO;
        reject(&bad);
        bad.refs[pos] = if pos == 0 {
            hash_index(b"class")
        } else {
            hash_data(b"class")
        };
        reject(&bad);
        bad.refs[pos].tag.0 |= 0x40;
        reject(&bad);
    }
    let mut bad = env.clone();
    bad.refs.push(hash_index(b"unused"));
    reject(&bad);
    bad.refs.truncate(1);
    reject(&bad);
}

#[test]
fn encoder_checks_ids_classes_and_page_lengths() {
    let edits: [fn(&mut VividSnapshotIndex); 14] = [
        |i: &mut VividSnapshotIndex| i.state_blob = BlobId::ZERO,
        |i| i.state_blob = i.ram_root,
        |i| i.ram_root = BlobId::ZERO,
        |i| i.ram_root = i.state_blob,
        |i| i.disks[0].root = BlobId::ZERO,
        |i| i.disks[0].root.tag.0 |= 0x70,
        |i| i.parent_snapshot = Some(BlobId::ZERO),
        |i| i.parent_snapshot = Some(i.state_blob),
        |i| i.host_page_size = 0,
        |i| i.host_page_size = 3,
        |i| i.host_page_size = 2048,
        |i| i.ram_bytes += 4096,
        |i| i.ram_bytes += 1,
        |i| i.disks[0].bytes += 1,
    ];
    for edit in edits {
        let mut index = example();
        edit(&mut index);
        assert!(index.to_envelope().is_err());
    }
}
