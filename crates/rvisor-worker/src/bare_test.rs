use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn result_file_roundtrip_and_validation() {
    let tmp = TempDir::new("rvisor-bare-result");
    assert_eq!(read_result(&tmp.0), None);

    let id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x7Au8; 32],
    );
    write_result_atomic(&tmp.0, id).unwrap();
    assert_eq!(read_result(&tmp.0), Some(id));

    // Zero result is rejected.
    write_result_atomic(&tmp.0, BlobId::ZERO).unwrap();
    assert_eq!(read_result(&tmp.0), None);

    // Truncated and trailing-garbage files are rejected.
    let path = result_path(&tmp.0);
    fs::write(&path, &id.to_bytes()[..BlobId::WIRE_LEN - 1]).unwrap();
    assert_eq!(read_result(&tmp.0), None);

    let mut extra = id.to_bytes().to_vec();
    extra.push(0xAA);
    fs::write(&path, extra).unwrap();
    assert_eq!(read_result(&tmp.0), None);

    // Invalid blob tag algorithm byte is rejected.
    let mut bad_tag = id.to_bytes();
    bad_tag[0] = 0xFF;
    fs::write(&path, bad_tag).unwrap();
    assert_eq!(read_result(&tmp.0), None);

    // Valid algorithm with non-index (data) blob tag is rejected.
    let data_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x7Au8; 32],
    );
    write_result_atomic(&tmp.0, data_id).unwrap();
    assert_eq!(read_result(&tmp.0), None);
}
