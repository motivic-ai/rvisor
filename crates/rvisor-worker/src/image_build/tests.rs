use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rvisor_blob::BlobId;

use super::sandbox::is_root_user;
use super::warden::{STEP_SANDBOX_SEQ, format_blob_id_hex, parse_blob_id_hex, read_output_tail};

#[test]
fn is_root_user_spellings() {
    for accepted in ["", "root", "0", "root:root", "root:0", "0:root", "0:0"] {
        assert!(is_root_user(accepted), "{accepted:?}");
    }
    for rejected in [
        " root ",
        "root ",
        " root",
        ":0",
        "0:",
        "root:",
        ":root",
        ":",
        "0:0:0",
        "ROOT",
        "00",
        "1000",
        "nobody",
        "root:1000",
        "1000:0",
    ] {
        assert!(!is_root_user(rejected), "{rejected:?}");
    }
}

#[test]
fn blob_id_hex_roundtrip_and_rejection() {
    let mut raw = [0xabu8; BlobId::WIRE_LEN];
    raw[0] = 1;
    let id = BlobId::from_bytes(raw);
    let hex = format_blob_id_hex(&id);
    assert_eq!(hex.len(), 66);
    assert_eq!(parse_blob_id_hex(&hex), Some(id));
    assert_eq!(parse_blob_id_hex(&hex.to_uppercase()), Some(id));
    assert_eq!(parse_blob_id_hex(""), None);
    assert_eq!(parse_blob_id_hex(&hex[..64]), None);
    assert_eq!(parse_blob_id_hex(&format!("+{}", &hex[1..])), None);
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rvisor-worker-{label}-{}-{}",
            std::process::id(),
            STEP_SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn output_tail_respects_limit_and_utf8_boundaries() {
    let dir = TestDir::new("tail-unit");
    let path = dir.path().join("out.log");

    // Multi-byte UTF-8 ('€' is 3 bytes) cut mid-character.
    let repeated = "€".repeat(100);
    std::fs::write(&path, repeated.as_bytes()).expect("write utf8");
    let tail = read_output_tail(&path, 10);
    assert!(tail.len() <= 10);
    assert!(!tail.contains('\u{FFFD}'), "clean char boundary: {tail:?}");
    assert_eq!(tail, "€€€");

    // Invalid UTF-8 bytes expand under lossy decoding and must still stay <= max_bytes.
    std::fs::write(&path, vec![0xFFu8; 64]).expect("write invalid");
    let bad_tail = read_output_tail(&path, 10);
    assert!(bad_tail.len() <= 10, "len={}", bad_tail.len());
    assert_eq!(bad_tail, "\u{FFFD}\u{FFFD}\u{FFFD}");
}
