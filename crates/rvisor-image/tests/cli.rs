#![forbid(unsafe_code)]

//! The `rvisor-image` binary, driven from outside.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, IndexKind, LocalDirStore, hex_decode_32, hex_encode,
};
use rvisor_image::ImageReader;
use sha2::{Digest, Sha256};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-cli-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
        .args(args)
        .output()
        .expect("run rvisor-image")
}

fn key_values(out: &Output) -> HashMap<String, String> {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| l.split_once('=').expect("key=value line"))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn blob_id(hex: &str) -> BlobId {
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    BlobId::from_bytes(bytes.try_into().expect("33 bytes"))
}

fn tree(root: &Path) {
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::write(root.join("bin/sh"), b"#!shell").unwrap();
    fs::set_permissions(root.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("etc/os-release"), b"NAME=test\n").unwrap();
    symlink("os-release", root.join("etc/link")).unwrap();
}

#[test]
fn directory_import_rejects_a_blob_dir_under_the_source() {
    let tmp = TempDir::new("overlap");
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a"), vec![0u8; 65_537]).unwrap();
    let alias = tmp.path().join("alias");
    symlink(&src, &alias).unwrap();

    for (blobs, format) in [
        (src.join("z"), Some("dir")),
        (alias.join("z/nested"), None),
        (tmp.path().join("missing/../src/z"), None),
        (src.join("missing/../../external"), None),
        (alias, None),
    ] {
        let mut args = vec![
            "import",
            src.to_str().unwrap(),
            "--blob-dir",
            blobs.to_str().unwrap(),
        ];
        if let Some(format) = format {
            args.extend(["--format", format]);
        }
        args.extend(["--", "/a"]);
        let out = run(&args);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{stderr}");
        assert!(
            stderr.contains("--blob-dir") && stderr.contains("source"),
            "{stderr}"
        );
        assert_eq!(fs::read_dir(&src).unwrap().count(), 1);
        assert!(!tmp.path().join("missing").exists());
    }
}

#[test]
fn directory_import_rejects_a_symlinked_data_directory() {
    reject_symlinked_store_directory("d");
}

#[test]
fn directory_import_rejects_a_symlinked_index_directory() {
    reject_symlinked_store_directory("i");
}

#[test]
fn directory_import_rejects_a_symlinked_lock_directory() {
    reject_symlinked_store_directory("locks");
}

fn reject_symlinked_store_directory(name: &str) {
    let tmp = TempDir::new("store-symlink");
    let src = tmp.path().join("src");
    let target = src.join("z");
    let store = tmp.path().join("store");
    fs::create_dir_all(&target).unwrap();
    fs::write(src.join("a"), vec![0u8; 65_537]).unwrap();
    fs::create_dir(&store).unwrap();
    symlink(&target, store.join(name)).unwrap();

    let out = run(&[
        "import",
        src.to_str().unwrap(),
        "--blob-dir",
        store.to_str().unwrap(),
        "--",
        "/a",
    ]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("--blob-dir") && stderr.contains("source"),
        "{stderr}"
    );
    assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn directory_import_accepts_a_source_beside_the_stores_write_directories() {
    let tmp = TempDir::new("store-parent");
    let store = tmp.path().join("store");
    let src = store.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a"), b"x").unwrap();

    let out = run(&[
        "import",
        src.to_str().unwrap(),
        "--blob-dir",
        store.to_str().unwrap(),
        "--",
        "/a",
    ]);
    let kv = key_values(&out);
    let store = LocalDirStore::open(store).unwrap();
    let reader = ImageReader::load(&store, &blob_id(&kv["image_id"])).unwrap();
    assert_eq!(reader.inode_count(), 2);
    assert!(reader.resolve_path("/a").unwrap().is_some());
}

/// A source named by a relative path may be deeper than an absolute path can say. The depth
/// is sized for Linux's 4,096-byte limit.
#[cfg(target_os = "linux")]
#[test]
fn directory_import_reads_a_tree_too_deep_for_an_absolute_path() {
    let tmp = TempDir::new("deep");
    let deep = format!("src{}", format!("/{}", "d".repeat(254)).repeat(16));
    let sh = |script: &str| {
        let status = Command::new("sh")
            .args(["-c", script, "sh", &deep])
            .current_dir(tmp.path())
            .status()
            .expect("run sh");
        assert!(status.success(), "{script}");
    };
    sh(r#"mkdir -p "$1""#);
    sh(r#"printf x > "$1/a""#);
    assert!(tmp.path().as_os_str().len() + deep.len() + 3 > 4096);

    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
        .args(["import", "src", "--format", "dir", "--blob-dir", "store"])
        .args(["--", "/a"])
        .current_dir(tmp.path())
        .output()
        .expect("run rvisor-image");
    let kv = key_values(&out);
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let reader = ImageReader::load(&store, &blob_id(&kv["image_id"])).unwrap();
    assert_eq!(reader.inode_count(), 18);
    assert!(
        reader
            .resolve_path(&format!("{}/a", &deep[3..]))
            .unwrap()
            .is_some()
    );
}

#[test]
fn import_writes_an_image_and_a_spec_the_store_resolves() {
    let tmp = TempDir::new("import");
    tree(&tmp.path().join("root"));
    let root = tmp.path().join("root");
    let blobs = tmp.path().join("blobs");
    let (root, blobs) = (root.to_str().unwrap(), blobs.to_str().unwrap());

    let kv = key_values(&run(&[
        "import",
        root,
        "--blob-dir",
        blobs,
        "--env",
        "A=b",
        "--",
        "/bin/sh",
        "-c",
        "true",
    ]));
    let image_id = blob_id(&kv["image_id"]);
    assert_eq!(hex_decode_32(&kv["image_digest"]).unwrap(), image_id.digest);
    let spec_id = BlobId::new(image_id.tag, hex_decode_32(&kv["spec_digest"]).unwrap());

    let store = LocalDirStore::open(blobs).unwrap();
    let spec = store.get_cold_boot_spec(&spec_id).unwrap();
    assert_eq!(spec.image, image_id);
    assert_eq!(spec.argv, ["/bin/sh", "-c", "true"]);
    assert_eq!(spec.env, ["A=b"]);
    let reader = ImageReader::load(&store, &image_id).unwrap();
    let ino = reader.resolve_path("/etc/os-release").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, ino).unwrap(), b"NAME=test\n");

    let respec = key_values(&run(&[
        "spec",
        &kv["image_id"],
        "--blob-dir",
        blobs,
        "--",
        "/bin/sh",
    ]));
    assert_eq!(respec["image_id"], kv["image_id"]);
    assert_ne!(respec["spec_digest"], kv["spec_digest"]);
    let spec_id = BlobId::new(image_id.tag, hex_decode_32(&respec["spec_digest"]).unwrap());
    assert_eq!(
        store.get_cold_boot_spec(&spec_id).unwrap().argv,
        ["/bin/sh"]
    );

    let out = run(&["spec", &kv["image_id"], "--blob-dir", blobs]);
    assert_eq!(out.status.code(), Some(1), "no argv and no image cmd");
    assert!(out.stdout.is_empty());
}

#[test]
fn ls_and_inspect_describe_the_image() {
    let tmp = TempDir::new("ls");
    tree(&tmp.path().join("root"));
    let root = tmp.path().join("root");
    let blobs = tmp.path().join("blobs");
    let (root, blobs) = (root.to_str().unwrap(), blobs.to_str().unwrap());
    let big: Vec<u8> = (0..3 * 512 * 1024 + 7).map(|i| (i % 251) as u8).collect();
    fs::write(Path::new(root).join("etc/big"), &big).unwrap();
    let kv = key_values(&run(&[
        "import",
        root,
        "--blob-dir",
        blobs,
        "--",
        "/bin/sh",
    ]));

    let out = run(&["ls", &kv["image_id"], "--blob-dir", blobs, "--hash"]);
    assert!(out.status.success());
    let listing = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = listing.lines().collect();
    assert_eq!(lines.len(), 7, "{listing}");
    assert!(lines[0].starts_with("040") && lines[0].ends_with(" /"));
    let sha = |data: &[u8]| hex_encode(&Sha256::digest(data));
    let has = |line: String| assert!(lines.contains(&line.as_str()), "{line}\n{listing}");
    let meta = fs::metadata(root).unwrap();
    let owner = format!("{} {}", meta.uid(), meta.gid());
    has(format!("100755 {owner} 7 1 {} /bin/sh", sha(b"#!shell")));
    has(format!(
        "100644 {owner} 10 1 {} /etc/os-release",
        sha(b"NAME=test\n")
    ));
    has(format!("120777 {owner} 10 1 - /etc/link -> os-release"));
    has(format!(
        "100644 {owner} {} 1 {} /etc/big",
        big.len(),
        sha(&big)
    ));

    let out = run(&["inspect", &kv["image_id"], "--blob-dir", blobs]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("inodes=7"), "{text}");
    assert!(text.contains("cmd=[]"), "{text}");
}

#[test]
fn import_of_a_rootfs_tarball_keeps_the_archive_owners() {
    let tmp = TempDir::new("rootfs-tar");
    let tar_path = tmp.path().join("rootfs.tar");
    let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o4755);
    header.set_uid(0);
    header.set_gid(42);
    header.set_cksum();
    builder
        .append_data(&mut header, "usr/bin/tool", &b"tool\n"[..])
        .unwrap();
    builder.finish().unwrap();
    drop(builder);
    let blobs = tmp.path().join("blobs");
    let (tar_path, blobs) = (tar_path.to_str().unwrap(), blobs.to_str().unwrap());

    let kv = key_values(&run(&[
        "import",
        tar_path,
        "--blob-dir",
        blobs,
        "--format",
        "rootfs",
        "--",
        "/usr/bin/tool",
    ]));
    let out = run(&["ls", &kv["image_id"], "--blob-dir", blobs]);
    let listing = String::from_utf8(out.stdout).unwrap();
    assert!(
        listing.contains("104755 0 42 5 1 - /usr/bin/tool\n"),
        "{listing}"
    );

    let out = run(&[
        "import",
        tar_path,
        "--blob-dir",
        blobs,
        "--",
        "/usr/bin/tool",
    ]);
    assert_eq!(out.status.code(), Some(1), "a rootfs is not a docker save");
    let out = run(&[
        "import",
        tar_path,
        "--blob-dir",
        blobs,
        "--format",
        "rootfs",
    ]);
    assert_eq!(out.status.code(), Some(1), "nothing to boot");
    assert!(out.stdout.is_empty());
}

fn rootfs_tar(path: &Path, entries: &[(&str, tar::EntryType, &str)]) {
    let mut builder = tar::Builder::new(fs::File::create(path).unwrap());
    for &(name, kind, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(if kind == tar::EntryType::Symlink {
            0o777
        } else {
            0o644
        });
        header.set_uid(0);
        header.set_gid(0);
        match kind {
            tar::EntryType::Symlink => {
                header.set_size(0);
                builder.append_link(&mut header, name, data).unwrap();
            }
            tar::EntryType::Char => {
                header.set_size(0);
                header.set_device_major(9).unwrap();
                header.set_device_minor(9).unwrap();
                builder
                    .append_data(&mut header, name, std::io::empty())
                    .unwrap();
            }
            _ => {
                header.set_size(data.len() as u64);
                builder
                    .append_data(&mut header, name, data.as_bytes())
                    .unwrap();
            }
        }
    }
    builder.finish().unwrap();
}

#[test]
fn ls_escapes_spaces_so_every_line_splits_into_its_fields() {
    use tar::EntryType::{Char, Regular, Symlink};
    let tmp = TempDir::new("ls-escape");
    let tar_path = tmp.path().join("rootfs.tar");
    rootfs_tar(
        &tar_path,
        &[
            ("sp ace", Regular, "x"),
            ("back\\slash", Regular, "x"),
            ("new\nline", Regular, "x"),
            ("l1 -> b", Symlink, "c"),
            ("l1", Symlink, "b -> c"),
            ("fake dev=1:3", Char, ""),
        ],
    );
    let blobs = tmp.path().join("blobs");
    let (tar_path, blobs) = (tar_path.to_str().unwrap(), blobs.to_str().unwrap());
    let kv = key_values(&run(&[
        "import",
        "--format",
        "rootfs",
        "--blob-dir",
        blobs,
        tar_path,
        "--",
        "/x",
    ]));

    let out = run(&["ls", "--hash", "--blob-dir", blobs, &kv["image_id"]]);
    assert!(out.status.success());
    let listing = String::from_utf8(out.stdout).unwrap();
    let sha_x = hex_encode(&Sha256::digest(b"x"));
    let expected = [
        format!("100644 0 0 1 1 {sha_x} /sp\\x20ace"),
        format!("100644 0 0 1 1 {sha_x} /back\\x5cslash"),
        format!("100644 0 0 1 1 {sha_x} /new\\x0aline"),
        "120777 0 0 1 1 - /l1\\x20->\\x20b -> c".to_owned(),
        "120777 0 0 6 1 - /l1 -> b\\x20->\\x20c".to_owned(),
        "020644 0 0 0 1 - /fake\\x20dev=1:3 dev=9:9".to_owned(),
    ];
    for line in &expected {
        assert!(listing.lines().any(|l| l == line), "{line}\n{listing}");
    }
    for line in listing.lines() {
        let fields = line.split(' ').count();
        let want = match &line[..2] {
            "12" => 9,
            "02" | "06" => 8,
            _ => 7,
        };
        assert_eq!(fields, want, "{line}");
    }
}

#[test]
fn a_refused_spec_names_the_stored_image_and_writes_no_spec() {
    let tmp = TempDir::new("refused");
    let tar_path = tmp.path().join("rootfs.tar");
    rootfs_tar(&tar_path, &[("tool", tar::EntryType::Regular, "t")]);
    let blobs = tmp.path().join("blobs");
    let (tar_path, blobs) = (tar_path.to_str().unwrap(), blobs.to_str().unwrap());

    let out = run(&[
        "import",
        tar_path,
        "--format",
        "rootfs",
        "--blob-dir",
        blobs,
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let store = LocalDirStore::open(blobs).unwrap();
    let kinds = || -> Vec<IndexKind> {
        let ids = store.list(Some(BlobClass::Index)).unwrap();
        ids.iter()
            .map(|(id, _)| store.get_index(id).unwrap().kind)
            .collect()
    };
    assert_eq!(kinds(), [IndexKind::ImageIndex], "no spec blob");
    let image_id = store.list(Some(BlobClass::Index)).unwrap()[0].0;
    let image_hex = hex_encode(&image_id.to_bytes());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains(&image_hex), "{stderr}");

    let kv = key_values(&run(&[
        "spec",
        &image_hex,
        "--blob-dir",
        blobs,
        "--",
        "/tool",
    ]));
    assert_eq!(kv["image_id"], image_hex);
    let mut after = kinds();
    after.sort_by_key(|k| *k as u16);
    assert_eq!(after, [IndexKind::Spec, IndexKind::ImageIndex]);
}

#[test]
fn bad_arguments_exit_2_and_a_missing_image_exits_1() {
    let tmp = TempDir::new("bad");
    let blobs = tmp.path().join("blobs");
    let blobs = blobs.to_str().unwrap();
    let id = format!("81{}", "ab".repeat(32));
    for args in [
        &["frobnicate"][..],
        &["pull", "ubuntu:24.04"],
        &["import", "--blob-dir", blobs],
        &["spec", &id, "--blob-dir", blobs, "--env", "NOEQUALS"],
        &["spec", &id, "--blob-dir", blobs, "--env", "=v"],
        &["spec", &id, "--blob-dir", blobs, "--bogus"],
        &["spec", "nothex", "--blob-dir", blobs],
        &["spec", &id.replace("81", "+1"), "--blob-dir", blobs],
        &[
            "spec",
            &id,
            "--blob-dir",
            blobs,
            "--platform",
            "linux/arm64",
        ],
        &["import", "x", "--blob-dir", blobs, "--platform", "linux"],
        &["import", "x", "--blob-dir", blobs, "--format", "zip"],
        &["import", "x", "--blob-dir", blobs, "--hash"],
        &["pull", "x", "--blob-dir", blobs, "--platform", "nonsense"],
        &["pull", "x", "--blob-dir", blobs, "--tag", "a:b"],
        &["inspect", &id, "--blob-dir", blobs, "--env", "A=b"],
        &["inspect", &id, "--blob-dir", blobs, "--", "/bin/sh"],
        &["ls", &id, "--blob-dir", blobs, "--format", "oci"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(
        !Path::new(blobs).exists(),
        "a bad command line touches nothing"
    );
    for args in [
        &["spec", &id, "--blob-dir", blobs, "--", "/bin/sh"][..],
        &["import", "/nonexistent/archive.tar", "--blob-dir", blobs],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty());
    }
    let out = run(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("Usage:"));
}

#[test]
fn import_budget_flags_enforce_limits_and_reject_bad_values() {
    let tmp = TempDir::new("import-budgets");
    let root = tmp.path().join("root");
    tree(&root);
    let tar_path = tmp.path().join("rootfs.tar");
    rootfs_tar(
        &tar_path,
        &[
            ("a.txt", tar::EntryType::Regular, "hello"),
            ("b.txt", tar::EntryType::Regular, "world"),
            ("c.txt", tar::EntryType::Regular, "12345"),
        ],
    );
    let blobs = tmp.path().join("blobs");
    let (root_s, tar_s, blobs_s) = (
        root.to_str().unwrap(),
        tar_path.to_str().unwrap(),
        blobs.to_str().unwrap(),
    );

    // Invalid budget values exit 2 (bad command line).
    for bad in [
        &[
            "import",
            root_s,
            "--blob-dir",
            blobs_s,
            "--max-total-inodes",
            "0",
        ][..],
        &[
            "import",
            root_s,
            "--blob-dir",
            blobs_s,
            "--max-archive-bytes",
            "notanumber",
        ],
        &[
            "import",
            root_s,
            "--blob-dir",
            blobs_s,
            "--max-layer-entries",
            "0",
        ],
    ] {
        let out = run(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        assert!(out.stdout.is_empty());
    }

    // Exceeding `--max-total-inodes` on a directory import exits 1 with a clear error.
    let out = run(&[
        "import",
        root_s,
        "--blob-dir",
        blobs_s,
        "--max-total-inodes",
        "3",
        "--",
        "/bin/sh",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("max_total_inodes"), "{stderr}");

    // Exceeding `--max-layer-entries` on a rootfs tarball import exits 1.
    let out = run(&[
        "import",
        tar_s,
        "--format",
        "rootfs",
        "--blob-dir",
        blobs_s,
        "--max-layer-entries",
        "2",
        "--",
        "/a.txt",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("max_layer_entries"), "{stderr}");

    // Exceeding `--max-archive-bytes` on a rootfs tarball import exits 1.
    let out = run(&[
        "import",
        tar_s,
        "--format",
        "rootfs",
        "--blob-dir",
        blobs_s,
        "--max-archive-bytes",
        "128",
        "--",
        "/a.txt",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("max_archive_bytes"), "{stderr}");

    // Generous budget succeeds.
    let kv = key_values(&run(&[
        "import",
        tar_s,
        "--format",
        "rootfs",
        "--blob-dir",
        blobs_s,
        "--max-total-inodes",
        "10",
        "--max-layer-entries",
        "10",
        "--",
        "/a.txt",
    ]));
    assert!(kv.contains_key("image_id"));
}

#[test]
fn binary_reports_monotonic_version_tag() {
    let expected = format!("rvisor-image {}\n", rvisor_protocol::BINARY_VERSION_TAG);
    for arg in ["-V", "--version", "version"] {
        let out = run(&[arg]);
        assert!(
            out.status.success(),
            "arg {arg} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
    // Reject trailing garbage after `version` or `--version` with exit code 2.
    for extra in [&["version", "extra"][..], &["--version", "extra"][..]] {
        let out = run(extra);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {extra:?}");
    }
}
