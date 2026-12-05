use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, SnapshotParts};

use super::*;

fn sample_blob(class: BlobClass, fill: u8) -> BlobId {
    BlobId::new(BlobTag::new(HashAlgorithm::Sha256Leaf, class), [fill; 32])
}

fn sample_manifest(with_disk: bool) -> VividSnapshotManifest {
    VividSnapshotManifest {
        arch: VividArchTag::host(),
        parts: u16::from(SnapshotParts::FS_AND_MEMORY.0),
        ram_bytes: 256 * 1024 * 1024,
        vcpus: 2,
        machine_view_digest: [0x5a; 32],
        state_blob: sample_blob(BlobClass::Data, 0x11),
        ram_tree_blob: sample_blob(BlobClass::Index, 0x22),
        disk_tree_blob: with_disk.then(|| sample_blob(BlobClass::Index, 0x33)),
        disk_bytes: if with_disk { 64 * 1024 * 1024 } else { 0 },
    }
}

#[test]
fn round_trip_without_disk_tree() {
    let manifest = sample_manifest(false);
    let encoded = manifest.encode();
    let decoded = VividSnapshotManifest::decode(&encoded).expect("decode without disk");
    assert_eq!(decoded, manifest);
}

#[test]
fn round_trip_with_disk_tree() {
    let manifest = sample_manifest(true);
    let encoded = manifest.encode();
    let decoded = VividSnapshotManifest::decode(&encoded).expect("decode with disk");
    assert_eq!(decoded, manifest);
}

#[test]
fn rejects_bad_magic() {
    let mut encoded = sample_manifest(false).encode();
    encoded[0] ^= 0xff;
    assert_eq!(
        VividSnapshotManifest::decode(&encoded),
        Err(ManifestError::BadMagic)
    );
}

#[test]
fn rejects_unsupported_version() {
    let mut encoded = sample_manifest(false).encode();
    encoded[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        VividSnapshotManifest::decode(&encoded),
        Err(ManifestError::UnsupportedVersion(2))
    );
}

#[test]
fn rejects_truncated_payload() {
    let encoded = sample_manifest(true).encode();
    for cut in [0, 4, 8, 12, 50, encoded.len() - 1] {
        assert_eq!(
            VividSnapshotManifest::decode(&encoded[..cut]),
            Err(ManifestError::Truncated),
            "expected Truncated at len {cut}"
        );
    }
}

#[test]
fn rejects_trailing_bytes() {
    for with_disk in [false, true] {
        let mut encoded = sample_manifest(with_disk).encode();
        encoded.push(0x00);
        assert_eq!(
            VividSnapshotManifest::decode(&encoded),
            Err(ManifestError::TrailingBytes)
        );
    }
}

#[test]
fn rejects_unknown_arch_byte() {
    let mut encoded = sample_manifest(false).encode();
    encoded[12] = 99;
    assert_eq!(
        VividSnapshotManifest::decode(&encoded),
        Err(ManifestError::UnknownArch(99))
    );
}

#[test]
fn rejects_invalid_disk_presence_flag() {
    let mut encoded = sample_manifest(false).encode();
    let last = encoded.len() - 1;
    encoded[last] = 2;
    assert_eq!(
        VividSnapshotManifest::decode(&encoded),
        Err(ManifestError::InvalidFlag("has_disk_tree"))
    );
}
