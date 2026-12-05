use super::*;
use rvisor_blob::{format_blob_id_hex, hash_index};

fn parse(args: &[&str]) -> Result<Args, String> {
    parse_args(args.iter().map(|s| (*s).to_owned()))
}

#[test]
fn parse_args_supports_equals_form_for_value_flags() {
    let args = parse(&[
        "import",
        "/tmp/rootfs.tar",
        "--blob-dir=/var/lib/blobs",
        "--format=rootfs",
        "--tag=app:v1",
        "--platform=linux/arm64",
        "--max-archive-bytes=1024",
        "--max-layer-uncompressed-bytes=2048",
        "--max-layer-entries=64",
        "--max-total-uncompressed-bytes=4096",
        "--max-total-inodes=128",
        "--env=FOO=bar=baz",
        "--",
        "/bin/sh",
        "-c",
        "echo hi",
    ])
    .expect("parse --flag=value arguments");

    assert_eq!(args.command, "import");
    assert_eq!(args.target, "/tmp/rootfs.tar");
    assert_eq!(args.blob_dir, PathBuf::from("/var/lib/blobs"));
    assert_eq!(args.format.as_deref(), Some("rootfs"));
    assert_eq!(args.tag.as_deref(), Some("app:v1"));
    assert_eq!(
        args.platform,
        Some(TargetPlatform::parse("linux/arm64").unwrap())
    );
    assert_eq!(args.max_archive_bytes, Some(1024));
    assert_eq!(args.max_layer_uncompressed_bytes, Some(2048));
    assert_eq!(args.max_layer_entries, Some(64));
    assert_eq!(args.max_total_uncompressed_bytes, Some(4096));
    assert_eq!(args.max_total_inodes, Some(128));
    assert_eq!(args.env, vec!["FOO=bar=baz"]);
    assert_eq!(args.argv, vec!["/bin/sh", "-c", "echo hi"]);
}

#[test]
fn parse_args_rejects_value_on_boolean_flags() {
    let err = parse(&[
        "pull",
        "ubuntu:24.04",
        "--blob-dir=/tmp/blobs",
        "--insecure-http=true",
    ])
    .err()
    .expect("boolean flag with =value must fail");
    assert!(err.contains("--insecure-http"), "got: {err}");

    let id = format_blob_id_hex(&hash_index(b"test"));
    let err = parse(&["ls", &id, "--blob-dir=/tmp/blobs", "--hash=1"])
        .err()
        .expect("--hash=1 must fail");
    assert!(err.contains("--hash"), "got: {err}");
}

#[test]
fn parse_args_validates_blob_id_hex_for_spec_inspect_and_ls() {
    let id = hash_index(b"image-index");
    let hex = format_blob_id_hex(&id);

    let parsed = parse(&["inspect", &hex, "--blob-dir=/tmp/blobs"]).unwrap();
    assert_eq!(parsed.image_id, Some(id));

    let bad_err = parse(&["inspect", "not-a-blob-id", "--blob-dir=/tmp/blobs"])
        .err()
        .expect("invalid hex must fail");
    assert!(bad_err.contains("66-hex-digit"), "got: {bad_err}");

    // Unknown hash algorithm tag (0x00) is also rejected via rvisor_blob::parse_blob_id_hex.
    let bad_tag = format!("00{}", &hex[2..]);
    assert!(parse(&["ls", &bad_tag, "--blob-dir=/tmp/blobs"]).is_err());
}

#[cfg(unix)]
#[test]
fn check_blob_dir_rejects_symlink_to_source_subdir_with_parent_dir() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::Builder::new()
        .prefix("rvisor-image-main-test-")
        .tempdir()
        .expect("tempdir");
    let source = tmp.path().join("source");
    let sub = source.join("sub");
    std::fs::create_dir_all(&sub).expect("create source/sub");

    let link = tmp.path().join("link");
    symlink(&sub, &link).expect("create symlink to source/sub");

    // `/tmp/.../link/..` resolves physically to `<source>`, NOT `<tmp>`.
    let err = check_blob_dir(&source, &link.join(".."))
        .expect_err("symlink-to-source/sub + .. must be rejected");
    assert!(
        err.contains("--blob-dir must be outside the source directory"),
        "got: {err}"
    );

    // Non-existent component created under `<source>/sub` before a later `..` must also fail.
    let err = check_blob_dir(&source, &link.join("newdir").join("..").join(".."))
        .expect_err("missing dir under symlink-to-source/sub before .. must be rejected");
    assert!(
        err.contains("--blob-dir must be outside the source directory"),
        "got: {err}"
    );

    // An outside directory (even with a non-existent child + `..`) must remain allowed.
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("create outside");
    check_blob_dir(&source, &outside.join("newdir").join(".."))
        .expect("outside blob dir must be accepted");
}
