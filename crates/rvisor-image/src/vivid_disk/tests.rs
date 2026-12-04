use std::env;
use std::fs;
use std::sync::atomic::Ordering;

use crate::format::{ImageXattr, InodeKind};

use super::lower::{parse_lower_file_key, parse_lower_tmp_key};
use super::stage::{ss_quoted_len, write_ss_quoted, write_xattr_cmds};
use super::tools::{RemoveDirOnDrop, is_mke2fs_out_of_space};
use super::tree::parse_overlay_path;
use super::*;

#[test]
fn encode_ext4_time_handles_negative_zero_2038_and_clamping() {
    assert_eq!(encode_ext4_time(0, 0), (0, 0));
    assert_eq!(encode_ext4_time(-1, 0), (0xffff_ffff, 0));
    assert_eq!(encode_ext4_time(-86_400, 0), (0xfffe_ae80, 0));
    assert_eq!(encode_ext4_time(i64::from(i32::MAX), 0), (0x7fff_ffff, 0));
    assert_eq!(
        encode_ext4_time(i64::from(i32::MAX) + 1, 0),
        (0x8000_0000, 1)
    );
    assert_eq!(
        encode_ext4_time(4_102_444_800, 123_456_789),
        (0xf486_5700, (123_456_789 << 2) | 1)
    );
    assert_eq!(encode_ext4_time(EXT4_MAX_TIME_SEC, 0), (0x7fff_ffff, 3));
    assert_eq!(encode_ext4_time(i64::MAX, 0), (0x7fff_ffff, 3));
    assert_eq!(encode_ext4_time(i64::MIN, 0), (0x8000_0000, 0));
}

#[test]
fn host_attributes_the_image_does_not_set_are_removed_by_the_script() {
    let dir = env::temp_dir().join(format!(
        "rvisor-vdisk-unit-{}-{}",
        std::process::id(),
        UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).unwrap();
    let _guard = RemoveDirOnDrop(dir.clone());
    let node = DiskNode {
        kind: InodeKind::Regular,
        mode: 0o644,
        uid: 0,
        gid: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
        payload: NodePayload::OverlayRegular(Vec::new()),
        xattrs: vec![ImageXattr {
            name: b"user.keep".to_vec(),
            value: b"v".to_vec(),
        }],
    };
    let host = vec![b"security.selinux".to_vec(), b"user.keep".to_vec()];
    let mut script = Vec::new();
    let mut seq = 0;
    write_xattr_cmds(&mut script, &dir, &mut seq, Some(b"f"), &node, Some(&host)).unwrap();
    write_xattr_cmds(&mut script, &dir, &mut seq, None, &node, Some(&host)).unwrap();
    assert_eq!(
        String::from_utf8(script).unwrap(),
        "ea_rm \"./f\" \"security.selinux\"\n\
         ea_set -f \"0\" -- \"./f\" \"user.keep\"\n\
         ea_rm \"/\" \"security.selinux\"\n\
         ea_set -f \"1\" -- \"/\" \"user.keep\"\n"
    );
}

#[test]
fn ss_quoting_doubles_quotes_and_preserves_backslashes() {
    let quote = |b: &[u8]| {
        let mut out = Vec::new();
        write_ss_quoted(&mut out, b).unwrap();
        assert_eq!(out.len(), ss_quoted_len(b));
        out
    };
    assert_eq!(quote(b"/a b"), b"\"/a b\"");
    assert_eq!(quote(b"/with\"quote"), b"\"/with\"\"quote\"");
    assert_eq!(quote(b"/with\\slash"), b"\"/with\\slash\"");
    assert_eq!(quote(b"/with\\\"both"), b"\"/with\\\"\"both\"");
}

#[test]
fn out_of_space_classifier_matches_mke2fs_messages() {
    assert!(is_mke2fs_out_of_space(
        "mke2fs: Could not allocate block in ext2 filesystem while populating file system"
    ));
    assert!(is_mke2fs_out_of_space(
        "__populate_fs: Could not allocate inode in ext2 filesystem while writing file \"f\""
    ));
    assert!(is_mke2fs_out_of_space(
        "mke2fs: Not enough space to build proposed filesystem"
    ));
    assert!(!is_mke2fs_out_of_space("mke2fs: Permission denied"));
}

#[test]
fn parse_overlay_path_rejects_escapes_and_newlines() {
    assert!(parse_overlay_path("").is_err());
    assert!(parse_overlay_path("relative/path").is_err());
    assert!(parse_overlay_path("/../escape").is_err());
    assert!(parse_overlay_path("/a/../../escape").is_err());
    assert!(parse_overlay_path("/a/./b").is_err());
    assert!(parse_overlay_path("/bad\nname").is_err());
    assert!(parse_overlay_path("/bad\rname").is_err());
    assert!(parse_overlay_path("/bad\0name").is_err());
    assert_eq!(parse_overlay_path("/").unwrap(), Vec::<Vec<u8>>::new());
    assert_eq!(
        parse_overlay_path("/sbin/vivid-init").unwrap(),
        vec![b"sbin".to_vec(), b"vivid-init".to_vec()]
    );
}

#[test]
fn parse_lower_file_and_tmp_key_accepts_only_64_hex_names() {
    let key = "0123456789abcdef".repeat(4);
    assert_eq!(
        parse_lower_file_key(&format!("{key}.erofs")),
        Some(key.as_str())
    );
    assert_eq!(parse_lower_file_key(&format!("{key}.lock")), None);
    assert_eq!(parse_lower_file_key("short.erofs"), None);
    assert_eq!(
        parse_lower_file_key(&format!("{}.erofs", key.to_uppercase())),
        None
    );

    assert_eq!(
        parse_lower_tmp_key(&format!(".{key}.erofs.tmp-1234-5")),
        Some(key.as_str())
    );
    assert_eq!(parse_lower_tmp_key(&format!(".{key}.erofs.tmp-")), None);
    assert_eq!(parse_lower_tmp_key(&format!("{key}.erofs.tmp-1-0")), None);
    assert_eq!(parse_lower_tmp_key(".short.erofs.tmp-1-0"), None);
}
