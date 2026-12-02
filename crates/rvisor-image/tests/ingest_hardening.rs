#![forbid(unsafe_code)]

//! Ingest and index validation on hostile input: trees deeper than `PATH_MAX`, over-long names
//! and symlink targets, directory cycles and aliases in a crafted index, and the platform taken
//! from a multi-platform OCI layout.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore, hash_data, hex_encode};
use rvisor_image::format::{MAX_NAME_LEN, MAX_PATH_LEN};
use rvisor_image::{
    DIRENT_RECORD_LEN, IMAGE_HEADER_LEN, INODE_RECORD_LEN, ImageConfig, ImageDirent, ImageError,
    ImageIndex, ImageInode, ImageInodeId, ImageReader, IngestOptions, InodeKind, TargetPlatform,
    ingest_dir, ingest_oci_dir, ingest_oci_tar, ingest_rootfs_tar,
};
use tar::{Builder, EntryType, Header};

#[path = "support/whiteout_cases.rs"]
mod whiteout_cases;
use whiteout_cases::{WhiteoutCase, whiteout_cases};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-hardening-{label}-{}-{n}",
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

/// Far below a test thread's default, so a recursion over the depth of a tree overflows here.
const SMALL_STACK: usize = 256 * 1024;

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("join")
}

/// A tar of `(path, kind, data)`: a file's bytes, a link's target, nothing for a directory.
fn tar_of(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
    let mut builder = Builder::new(Vec::new());
    for &(path, kind, data) in entries {
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o755);
        if matches!(kind, EntryType::Symlink | EntryType::Link) {
            header.set_size(0);
            let target = std::str::from_utf8(data).expect("utf-8 target");
            builder
                .append_link(&mut header, path, target)
                .expect("append link");
        } else {
            header.set_size(data.len() as u64);
            builder
                .append_data(&mut header, path, data)
                .expect("append");
        }
    }
    builder.into_inner().expect("finish tar")
}

fn chain(name: &str, depth: usize) -> String {
    vec![name; depth].join("/")
}

fn rootfs(tmp: &TempDir, tar: &[u8]) -> Result<(LocalDirStore, ImageReader), ImageError> {
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let res = ingest_rootfs_tar(
        &store,
        tar,
        ImageConfig::default(),
        &IngestOptions::default(),
    )?;
    let reader = ImageReader::load(&store, &res.image_id)?;
    Ok((store, reader))
}

#[test]
fn a_tree_as_deep_as_path_max_allows_is_ingested_on_a_small_stack() {
    let deepest = format!("{}/f", chain("d", MAX_PATH_LEN / 2 - 1));
    assert_eq!(deepest.len() + 1, MAX_PATH_LEN - 1);
    let tar = tar_of(&[(&deepest, EntryType::Regular, b"x")]);
    let inodes = on_small_stack(move || {
        let tmp = TempDir::new("deep-ok");
        let (_store, reader) = rootfs(&tmp, &tar).expect("ingest");
        let ino = reader
            .resolve_path(&format!("/{deepest}"))
            .unwrap()
            .unwrap();
        assert_eq!(reader.getattr(ino).unwrap().kind, InodeKind::Regular);
        reader.inode_count()
    });
    assert_eq!(inodes, MAX_PATH_LEN / 2 + 1);
}

#[test]
fn a_tree_deeper_than_path_max_is_refused() {
    let tmp = TempDir::new("deep-refused");
    let deep = format!("{}/f", chain("d", 6000));
    let tar = tar_of(&[(&deep, EntryType::Regular, b"x")]);
    let err = rootfs(&tmp, &tar).map(|_| ()).unwrap_err();
    assert!(matches!(err, ImageError::InvalidPath(_)), "{err:?}");

    let name = "n".repeat(MAX_NAME_LEN);
    let fits = format!("{}/{}", chain(&name, 15), &name[1..]);
    assert_eq!(fits.len() + 1, MAX_PATH_LEN);
    rootfs(&tmp, &tar_of(&[(&fits, EntryType::Regular, b"x")])).expect("4095 bytes fit");
    let over = format!("{fits}x");
    assert!(rootfs(&tmp, &tar_of(&[(&over, EntryType::Regular, b"x")])).is_err());

    let long_name = "n".repeat(MAX_NAME_LEN + 1);
    assert!(rootfs(&tmp, &tar_of(&[(&long_name, EntryType::Regular, b"x")])).is_err());

    let target = "t".repeat(MAX_PATH_LEN);
    let (_store, reader) = rootfs(
        &tmp,
        &tar_of(&[("l", EntryType::Symlink, target.as_bytes())]),
    )
    .unwrap();
    let ino = reader.resolve_path("/l").unwrap().unwrap();
    assert_eq!(reader.readlink(ino).unwrap().len(), MAX_PATH_LEN);
    let target = "t".repeat(MAX_PATH_LEN + 1);
    assert!(
        rootfs(
            &tmp,
            &tar_of(&[("l", EntryType::Symlink, target.as_bytes())])
        )
        .is_err()
    );

    let link_target = "a/".repeat(4 * 1024 * 1024);
    let tar = tar_of(&[
        ("a", EntryType::Regular, b"x"),
        ("h", EntryType::Link, link_target.as_bytes()),
    ]);
    let err = rootfs(&tmp, &tar).map(|_| ()).unwrap_err();
    assert!(matches!(err, ImageError::InvalidPath(_)), "{err:?}");
}

#[test]
fn whiteouts_are_measured_by_their_target_on_import() {
    for WhiteoutCase {
        lower,
        upper,
        outcome,
    } in whiteout_cases()
    {
        let layer = |paths: &[String]| {
            let entries: Vec<(&str, EntryType, &[u8])> = paths
                .iter()
                .map(|p| (p.as_str(), EntryType::Regular, &b""[..]))
                .collect();
            tar_of(&entries)
        };
        let tmp = TempDir::new("whiteout");
        let layout = tmp.path().join("layout");
        write_layout(
            &layout,
            &[LayoutImage {
                platform: None,
                layers: vec![layer(&lower), layer(&upper)],
                cmd: "/x",
            }],
            false,
        );
        let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
        let res = ingest_oci_dir(&store, &layout, &IngestOptions::default());
        let what = format!("upper layer of a {}-byte path", upper[0].len());
        let Some((absent, present)) = outcome else {
            assert!(
                matches!(res, Err(ImageError::InvalidPath(_))),
                "{what}: {res:?}"
            );
            continue;
        };
        let reader = ImageReader::load(&store, &res.expect(&what).image_id).unwrap();
        for p in absent {
            assert!(
                reader.resolve_path(&format!("/{p}")).unwrap().is_none(),
                "{what}"
            );
        }
        for p in present {
            assert!(
                reader.resolve_path(&format!("/{p}")).unwrap().is_some(),
                "{what}"
            );
        }
    }
}

#[test]
fn a_symlinked_parent_builds_a_tree_deeper_than_path_max_that_loads_and_lists() {
    let tmp = TempDir::new("deep-symlink");
    let name = "n".repeat(MAX_NAME_LEN);
    let base = chain(&name, 12);
    let below = chain(&name, 8);
    let deepest = format!("{base}/{below}/f");
    assert!(deepest.len() + 1 > MAX_PATH_LEN);
    let tar = tar_of(&[
        (&format!("{base}/x"), EntryType::Regular, b"x"),
        ("s", EntryType::Symlink, base.as_bytes()),
        (&format!("s/{below}/f"), EntryType::Regular, b"y"),
    ]);
    let blobs = tmp.path().join("blobs");
    let blobs_for_thread = blobs.clone();
    let id = on_small_stack(move || {
        let store = LocalDirStore::open(&blobs_for_thread).unwrap();
        let res = ingest_rootfs_tar(
            &store,
            tar.as_slice(),
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .expect("a tree deeper than PATH_MAX through a symlinked parent ingests");
        let reader = ImageReader::load(&store, &res.image_id).unwrap();
        for path in [format!("/{base}/{below}/f"), format!("/s/{below}/f")] {
            let ino = reader.resolve_path(&path).unwrap().unwrap();
            assert_eq!(reader.read_file(&store, ino).unwrap(), b"y");
        }
        hex_encode(&res.image_id.to_bytes())
    });

    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
        .args(["ls", &id, "--blob-dir", blobs.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let listing = String::from_utf8(out.stdout).unwrap();
    let line = format!(" /{deepest}");
    assert!(
        listing.lines().any(|l| l.ends_with(&line)),
        "deepest file listed"
    );
}

#[test]
fn ingest_dir_walks_a_deep_host_tree_on_a_small_stack() {
    let tmp = TempDir::new("deep-host");
    let root = tmp.path().join("root");
    let depth = (4000 - root.as_os_str().len()) / 2;
    let leaf = root.join(chain("d", depth));
    fs::create_dir_all(&leaf).unwrap();
    fs::write(leaf.join("f"), b"x").unwrap();
    let blobs = tmp.path().join("blobs");
    let inodes = on_small_stack(move || {
        let store = LocalDirStore::open(&blobs).unwrap();
        let res = ingest_dir(
            &store,
            &root,
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .expect("ingest_dir");
        res.stats.inode_count as usize
    });
    assert_eq!(inodes, depth + 2);
}

/// One OCI image: its layers and a config naming `cmd`.
struct LayoutImage {
    platform: Option<String>,
    layers: Vec<Vec<u8>>,
    cmd: &'static str,
}

fn put_blob(dir: &Path, bytes: &[u8]) -> String {
    let hex = hex_encode(&hash_data(bytes).digest);
    fs::write(dir.join("blobs/sha256").join(&hex), bytes).unwrap();
    format!("sha256:{hex}")
}

fn descriptor(media_type: &str, digest: &str, size: usize, extra: &str) -> String {
    format!(r#"{{"mediaType":"{media_type}","digest":"{digest}","size":{size}{extra}}}"#)
}

fn platform_field(platform: Option<&str>) -> String {
    let Some(platform) = platform else {
        return String::new();
    };
    let (os, arch) = platform.split_once('/').unwrap();
    format!(r#","platform":{{"os":"{os}","architecture":"{arch}"}}"#)
}

/// Write an OCI layout of `images` into `dir`; `nested` puts them behind one tagged descriptor
/// of a nested index, as `docker save` of a multi-platform image does.
fn write_layout(dir: &Path, images: &[LayoutImage], nested: bool) {
    fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
    fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    let mut descriptors = Vec::new();
    for image in images {
        let config = format!(r#"{{"config":{{"Cmd":["{}"]}}}}"#, image.cmd);
        let config_digest = put_blob(dir, config.as_bytes());
        let layers: Vec<String> = image
            .layers
            .iter()
            .map(|l| {
                let digest = put_blob(dir, l);
                descriptor(
                    "application/vnd.oci.image.layer.v1.tar",
                    &digest,
                    l.len(),
                    "",
                )
            })
            .collect();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{},"layers":[{}]}}"#,
            descriptor(
                "application/vnd.oci.image.config.v1+json",
                &config_digest,
                config.len(),
                ""
            ),
            layers.join(",")
        );
        let digest = put_blob(dir, manifest.as_bytes());
        descriptors.push(descriptor(
            "application/vnd.oci.image.manifest.v1+json",
            &digest,
            manifest.len(),
            &platform_field(image.platform.as_deref()),
        ));
    }
    descriptors.insert(
        0,
        descriptor(
            "application/vnd.oci.image.manifest.v1+json",
            &put_blob(dir, b"{}"),
            2,
            r#","platform":{"os":"unknown","architecture":"unknown"},"annotations":{"vnd.docker.reference.type":"attestation-manifest"}"#,
        ),
    );
    let mut index = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{}]}}"#,
        descriptors.join(",")
    );
    if nested {
        let digest = put_blob(dir, index.as_bytes());
        index = format!(
            r#"{{"schemaVersion":2,"manifests":[{}]}}"#,
            descriptor(
                "application/vnd.oci.image.index.v1+json",
                &digest,
                index.len(),
                r#","annotations":{"org.opencontainers.image.ref.name":"demo:1"}"#,
            )
        );
    }
    fs::write(dir.join("index.json"), index).unwrap();
}

fn tar_dir(dir: &Path) -> Vec<u8> {
    let mut builder = Builder::new(Vec::new());
    builder.append_dir_all(".", dir).unwrap();
    builder.into_inner().unwrap()
}

#[test]
fn an_opaque_whiteout_over_a_deep_tree_runs_on_a_small_stack() {
    let deep = chain("d", 2000);
    let lower = tar_of(&[(&format!("{deep}/f"), EntryType::Regular, b"f")]);
    let upper = tar_of(&[
        (&format!("{deep}/g"), EntryType::Regular, b"g"),
        (".wh..wh..opq", EntryType::Regular, b""),
    ]);
    let tmp = TempDir::new("deep-opq");
    let layout = tmp.path().join("layout");
    write_layout(
        &layout,
        &[LayoutImage {
            platform: None,
            layers: vec![lower, upper],
            cmd: "/g",
        }],
        false,
    );
    let blobs = tmp.path().join("blobs");
    on_small_stack(move || {
        let store = LocalDirStore::open(&blobs).unwrap();
        let res = ingest_oci_dir(&store, &layout, &IngestOptions::default()).expect("ingest");
        let reader = ImageReader::load(&store, &res.image_id).unwrap();
        assert!(
            reader
                .resolve_path(&format!("/{deep}/f"))
                .unwrap()
                .is_none()
        );
        assert!(
            reader
                .resolve_path(&format!("/{deep}/g"))
                .unwrap()
                .is_some()
        );
    });
}

fn other_platform() -> TargetPlatform {
    let other = if TargetPlatform::host_linux().arch == "arm64" {
        "linux/amd64"
    } else {
        "linux/arm64"
    };
    TargetPlatform::parse(other).unwrap()
}

fn two_platform_layout(dir: &Path, nested: bool) -> (String, String) {
    let host = TargetPlatform::host_linux().to_string();
    let other = other_platform().to_string();
    let image = |platform: &str| tar_of(&[("arch", EntryType::Regular, platform.as_bytes())]);
    write_layout(
        dir,
        &[
            LayoutImage {
                platform: Some(other.clone()),
                layers: vec![image(&other)],
                cmd: "/other",
            },
            LayoutImage {
                platform: Some(host.clone()),
                layers: vec![image(&host)],
                cmd: "/host",
            },
        ],
        nested,
    );
    (host, other)
}

fn arch_of(store: &LocalDirStore, res: &rvisor_image::IngestResult) -> String {
    let reader = ImageReader::load(store, &res.image_id).unwrap();
    let ino = reader.resolve_path("/arch").unwrap().unwrap();
    String::from_utf8(reader.read_file(store, ino).unwrap()).unwrap()
}

#[test]
fn an_oci_layout_import_takes_the_host_platform_or_the_one_asked_for() {
    for nested in [false, true] {
        let tmp = TempDir::new("platform");
        let layout = tmp.path().join("layout");
        let (host, other) = two_platform_layout(&layout, nested);
        let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
        let opts = IngestOptions::default();

        let res = ingest_oci_dir(&store, &layout, &opts).unwrap();
        assert_eq!(arch_of(&store, &res), host, "nested={nested}");
        let res_tar = ingest_oci_tar(&store, tar_dir(&layout).as_slice(), &opts).unwrap();
        assert_eq!(res_tar.image_id, res.image_id);

        let opts = IngestOptions::default().with_platform(other_platform());
        let res = ingest_oci_dir(&store, &layout, &opts).unwrap();
        assert_eq!(arch_of(&store, &res), other);
        let res_tar = ingest_oci_tar(&store, tar_dir(&layout).as_slice(), &opts).unwrap();
        assert_eq!(res_tar.image_id, res.image_id);

        if nested {
            let tagged = IngestOptions::default().with_repo_tag("demo:1");
            let res = ingest_oci_dir(&store, &layout, &tagged).unwrap();
            assert_eq!(arch_of(&store, &res), host);
            let err = ingest_oci_dir(&store, &layout, &opts.clone().with_repo_tag("x:1"));
            assert!(matches!(err, Err(ImageError::TagNotFound(_))), "{err:?}");
        }

        let absent = TargetPlatform::parse("linux/riscv64").unwrap();
        let err = ingest_oci_dir(&store, &layout, &opts.with_platform(absent)).unwrap_err();
        match &err {
            ImageError::PlatformNotFound {
                platform,
                available,
            } => {
                assert_eq!(platform, "linux/riscv64");
                assert_eq!(available, &[other.clone(), host.clone()]);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn import_platform_flag_picks_the_image_of_a_layout() {
    let tmp = TempDir::new("cli-platform");
    let layout = tmp.path().join("layout");
    let (host, other) = two_platform_layout(&layout, false);
    let blobs = tmp.path().join("blobs");
    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
            .args(["import", layout.to_str().unwrap()])
            .args(["--blob-dir", blobs.to_str().unwrap()])
            .args(extra)
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let id = stdout
            .lines()
            .find_map(|l| l.strip_prefix("image_id="))
            .map(str::to_owned);
        (
            out.status.code(),
            id,
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let store = LocalDirStore::open(&blobs).unwrap();
    let arch = |id: &str| {
        let bytes: Vec<u8> = (0..id.len() / 2)
            .map(|i| u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let id = rvisor_blob::BlobId::from_bytes(bytes.try_into().unwrap());
        let reader = ImageReader::load(&store, &id).unwrap();
        let ino = reader.resolve_path("/arch").unwrap().unwrap();
        String::from_utf8(reader.read_file(&store, ino).unwrap()).unwrap()
    };

    let (code, id, stderr) = run(&[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(arch(&id.unwrap()), host);
    let (code, id, stderr) = run(&["--platform", &other]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(arch(&id.unwrap()), other);
    let (code, id, stderr) = run(&["--platform", "linux/riscv64"]);
    assert_eq!(code, Some(1));
    assert!(id.is_none());
    assert!(stderr.contains("linux/riscv64"), "{stderr}");
}

/// `/a` (dir 2) holding `/a/x` (file 3), and `/b` (dir 4) holding one entry `loop` whose child
/// is the caller's to choose; the string pool is `abxloop`.
fn index_with_loop_entry(child: u32) -> ImageIndex {
    let inode = |id: u32, kind: InodeKind, data_start: u32, data_len: u32| ImageInode {
        id: ImageInodeId(id),
        kind,
        mode: 0o755,
        uid: 0,
        gid: 0,
        size: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink: 1,
        rdev_major: 0,
        rdev_minor: 0,
        data_start,
        data_len,
    };
    let dirent = |name_offset: u32, name_len: u32, child: u32, kind: InodeKind| ImageDirent {
        name_offset,
        name_len,
        child: ImageInodeId(child),
        kind,
    };
    ImageIndex {
        config: ImageConfig::default(),
        refs: Vec::new(),
        inodes: vec![
            inode(1, InodeKind::Directory, 0, 2),
            inode(2, InodeKind::Directory, 2, 1),
            inode(3, InodeKind::Regular, 0, 0),
            inode(4, InodeKind::Directory, 3, 1),
            inode(5, InodeKind::Directory, 0, 0),
        ],
        dirents: vec![
            dirent(0, 1, 2, InodeKind::Directory),
            dirent(1, 1, 4, InodeKind::Directory),
            dirent(2, 1, 3, InodeKind::Regular),
            dirent(3, 4, child, InodeKind::Directory),
        ],
        extents: Vec::new(),
        string_pool: b"abxloop".to_vec(),
        xattrs: Default::default(),
    }
}

#[test]
fn validate_requires_the_directories_to_be_a_tree() {
    index_with_loop_entry(5).validate().expect("a tree");
    for (child, why) in [(1, "the root"), (2, "a second parent"), (4, "itself")] {
        let err = index_with_loop_entry(child).validate().unwrap_err();
        assert!(
            err.to_string().contains("more than once"),
            "a dirent to {why}: {err}"
        );
    }
    let mut orphan = index_with_loop_entry(5);
    orphan.inodes[3].data_len = 0;
    let err = orphan.validate().unwrap_err();
    assert!(err.to_string().contains("not reachable"), "{err}");
}

#[test]
fn a_crafted_index_with_a_cycle_is_refused_by_the_reader_and_ls() {
    let tmp = TempDir::new("cycle");
    let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
    let valid = index_with_loop_entry(5);
    let mut payload = valid.encode_payload().unwrap();
    let child_at =
        IMAGE_HEADER_LEN + valid.inodes.len() * INODE_RECORD_LEN + 3 * DIRENT_RECORD_LEN + 8;
    assert_eq!(payload[child_at..child_at + 4], 5u32.to_le_bytes());
    payload[child_at..child_at + 4].copy_from_slice(&1u32.to_le_bytes());
    assert!(ImageIndex::decode_payload(Vec::new(), &payload).is_err());
    let env = IndexEnvelope::new(IndexKind::ImageIndex, Vec::new(), payload);
    let (id, _) = store.put_index(&env).unwrap();
    assert!(ImageReader::load(&store, &id).is_err());

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
            .args(["ls", &hex_encode(&id.to_bytes())])
            .args(["--blob-dir", tmp.path().join("blobs").to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(1),
        "ls must refuse, not loop"
    );
}

/// Kills and reaps the child when dropped, so a failing test leaks no process.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ls_prints_no_arrow_for_an_empty_symlink_target() {
    let tmp = TempDir::new("empty-target");
    let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
    let mut index = index_with_loop_entry(5);
    index.inodes[4] = ImageInode {
        kind: InodeKind::Symlink,
        mode: 0o777,
        ..index.inodes[2]
    };
    index.inodes[4].id = ImageInodeId(5);
    index.dirents[3].kind = InodeKind::Symlink;
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
        .args(["ls", &hex_encode(&id.to_bytes())])
        .args(["--blob-dir", tmp.path().join("blobs").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let listing = String::from_utf8(out.stdout).unwrap();
    assert!(
        listing.lines().any(|l| l == "120777 0 0 0 1 - /b/loop"),
        "{listing}"
    );
}

#[test]
fn packing_follows_the_surviving_tree_across_memory_budgets() {
    let tmp = TempDir::new("packing");
    let layout = tmp.path().join("layout");
    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();
    let file = EntryType::Regular;
    let lower = tar_of(&[
        ("z", file, b"duplicate"),
        ("h", EntryType::Link, b"z"),
        ("dead", file, b"lower content removed"),
        ("replace", file, b"lower content replaced"),
        ("limit", file, b"1234567890"),
        ("above", file, b"12345678901"),
        ("below-cap", file, b"abcdefghijklmno"),
        ("cap", file, b"abcdefghijklmnop"),
        ("cap-plus", file, b"abcdefghijklmnopq"),
        ("cap-plus-copy", file, b"abcdefghijklmnopq"),
        ("empty", file, b""),
    ]);
    let upper = tar_of(&[
        (".wh.dead", file, b""),
        ("replace", file, b"now"),
        ("a", file, b"duplicate"),
    ]);
    write_layout(
        &layout,
        &[LayoutImage {
            platform: None,
            layers: vec![lower, upper],
            cmd: "/x",
        }],
        false,
    );
    for (pack, threshold) in [(true, 10), (true, 100), (false, 10)] {
        let mut previous = None;
        for budget in [0, 9, usize::MAX] {
            let store = LocalDirStore::open(
                tmp.path()
                    .join(format!("store-{pack}-{threshold}-{budget}")),
            )
            .unwrap();
            let opts = IngestOptions::default()
                .with_blob_cap(16)
                .with_small_file_threshold(threshold)
                .with_pack_small_files(pack)
                .with_small_file_memory_budget(budget)
                .with_spool_dir(&spool);
            let result = ingest_oci_dir(&store, &layout, &opts).unwrap();
            let reader = ImageReader::load(&store, &result.image_id).unwrap();
            let refs: Vec<_> = reader
                .index()
                .refs
                .iter()
                .map(|id| (*id, store.get_verified(id).unwrap()))
                .collect();
            let inode = |path| reader.resolve_path(path).unwrap().unwrap();
            assert!(reader.resolve_path("/dead").unwrap().is_none());
            assert_eq!(inode("/h"), inode("/z"));
            assert_eq!(
                reader.file_extents(inode("/a")).unwrap(),
                reader.file_extents(inode("/z")).unwrap()
            );
            assert!(reader.file_extents(inode("/empty")).unwrap().is_empty());
            assert_eq!(reader.read_file(&store, inode("/replace")).unwrap(), b"now");
            assert_eq!(
                reader.file_extents(inode("/cap-plus")).unwrap(),
                reader.file_extents(inode("/cap-plus-copy")).unwrap()
            );
            let limit_extent = reader.file_extents(inode("/limit")).unwrap()[0];
            let packed = store.get_verified(&limit_extent.blob_id).unwrap();
            assert_eq!(
                packed,
                if pack {
                    &b"1234567890now"[..]
                } else {
                    b"1234567890"
                }
            );
            for (path, lengths) in [("/cap", &[16][..]), ("/cap-plus", &[16, 1][..])] {
                let extents = reader.file_extents(inode(path)).unwrap();
                assert_eq!(extents.iter().map(|e| e.len).collect::<Vec<_>>(), lengths);
                assert!(extents.iter().all(|e| e.blob_offset == 0));
            }
            assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
            let snapshot = (result.image_id, refs);
            if let Some(expected) = &previous {
                assert_eq!(&snapshot, expected);
            }
            previous = Some(snapshot);
        }
    }
}

#[test]
fn small_file_spool_is_lazy_and_anonymous_on_error() {
    let tmp = TempDir::new("spool-error");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let spool = tmp.path().join("spool");
    let opts = IngestOptions::default()
        .with_spool_dir(&spool)
        .with_small_file_memory_budget(3);
    let tar = tar_of(&[
        ("first", EntryType::Regular, b"abc"),
        ("second", EntryType::Regular, b"x"),
        ("third", EntryType::Regular, b"y"),
    ]);
    let ingest = |opts: &IngestOptions| {
        ingest_rootfs_tar(&store, tar.as_slice(), ImageConfig::default(), opts)
    };
    let error = ingest(&opts).unwrap_err();
    assert!(matches!(&error, ImageError::Io(e) if e.kind() == std::io::ErrorKind::NotFound));
    assert!(error.to_string().contains(&spool.display().to_string()));
    ingest(&opts.clone().with_small_file_memory_budget(5)).unwrap();
    fs::create_dir(&spool).unwrap();
    for (name, limited) in [
        ("max_layer_entries", opts.clone().with_max_layer_entries(2)),
        ("max_total_inodes", opts.clone().with_max_total_inodes(2)),
        (
            "max_layer_uncompressed_bytes",
            opts.clone().with_max_layer_uncompressed_bytes(2049),
        ),
        (
            "max_total_uncompressed_bytes",
            opts.with_max_total_uncompressed_bytes(2049),
        ),
    ] {
        let error = ingest(&limited).unwrap_err();
        assert!(
            matches!(&error, ImageError::InvalidArchive(message) if message.contains(name)),
            "{error}"
        );
        assert_eq!(
            error.to_string(),
            ingest(&limited.with_small_file_memory_budget(5))
                .unwrap_err()
                .to_string()
        );
        assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
    }
}

#[test]
fn tar_context_hardlinks_share_content_across_spool_and_memory() {
    use rvisor_image::{ContextUploadOptions, ingest_context_tar};

    let tmp = TempDir::new("context-spool");
    let spool = tmp.path().join("spool");
    fs::create_dir(&spool).unwrap();
    // 'a' sorts before the two copies of 'z', and the hard link expands to a context file.
    let tar = tar_of(&[
        ("z", EntryType::Regular, b"one"),
        ("a", EntryType::Regular, b"two"),
        ("b", EntryType::Link, b"z"),
        ("c", EntryType::Regular, b"one"),
    ]);
    let mut baseline = None;
    for budget in [usize::MAX, 3, 0] {
        let store = LocalDirStore::open(tmp.path().join(budget.to_string())).unwrap();
        let opts = ContextUploadOptions {
            ingest: IngestOptions::default()
                .with_small_file_memory_budget(budget)
                .with_spool_dir(&spool),
            ..Default::default()
        };
        let id = ingest_context_tar(&store, tar.as_slice(), &opts)
            .unwrap()
            .context_id;
        let reader = ImageReader::load(&store, &id).unwrap();
        assert_eq!(reader.index().refs.len(), 1);
        assert_eq!(
            store.get_verified(&reader.index().refs[0]).unwrap(),
            b"twoone"
        );
        assert_eq!(id, *baseline.get_or_insert(id));
        assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
    }
}

#[test]
fn pack_limit_is_inclusive_and_only_survivors_enter_the_packed_blob() {
    let tmp = TempDir::new("pack-limit");
    let layout = tmp.path().join("layout");
    let file = EntryType::Regular;
    let lower = tar_of(&[("z", file, b"Z"), ("dead", file, b"X"), ("a", file, b"Y")]);
    let upper = tar_of(&[
        ("c", file, b"123"),
        ("b", file, b"BB"),
        ("a", file, b"A"),
        (".wh.dead", file, b""),
    ]);
    write_layout(
        &layout,
        &[LayoutImage {
            platform: None,
            layers: vec![lower, upper],
            cmd: "/x",
        }],
        false,
    );
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let opts = IngestOptions::default()
        .with_blob_cap(8)
        .with_small_file_threshold(2)
        .with_spool_dir(tmp.path())
        .with_small_file_memory_budget(0);
    let result = ingest_oci_dir(&store, &layout, &opts).unwrap();
    let reader = ImageReader::load(&store, &result.image_id).unwrap();
    let blobs: Vec<_> = reader
        .refs()
        .iter()
        .map(|id| store.get_verified(id).unwrap())
        .collect();
    assert_eq!(blobs, [b"ABBZ".as_slice(), b"123"]);
}

#[cfg(unix)]
#[test]
fn directory_ingests_reject_a_spool_in_the_source_only_when_spilling() {
    use rvisor_image::{
        GpuUserspaceLayerConfig, ingest_build_context, ingest_gpu_userspace_layer_from_dir,
    };
    use std::time::SystemTime;

    let tmp = TempDir::new("nested-spool");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let root = tmp.path().join("src");
    let spool = root.join("z");
    fs::create_dir_all(&spool).unwrap();
    fs::write(root.join("a"), b"abc").unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
    fs::File::open(&spool).unwrap().set_modified(mtime).unwrap();
    let opts = IngestOptions::default()
        .with_spool_dir(&spool)
        .with_small_file_memory_budget(0);
    let res = ingest_dir(&store, &root, ImageConfig::default(), &opts);
    assert_eq!(fs::metadata(&spool).unwrap().modified().unwrap(), mtime);
    assert!(matches!(res, Err(ImageError::InvalidPath(_))), "{res:?}");
    ingest_dir(
        &store,
        &root,
        ImageConfig::default(),
        &opts.clone().with_small_file_memory_budget(3),
    )
    .unwrap();

    let alias = tmp.path().join("spool-alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let opts = opts.with_spool_dir(alias);
    fs::write(root.join(".dockerignore"), b"z\n").unwrap();
    assert!(matches!(
        ingest_build_context(&store, &root, &opts),
        Err(ImageError::InvalidPath(_))
    ));
    fs::write(root.join(".dockerignore"), [0xff]).unwrap();
    assert!(matches!(
        ingest_build_context(&store, &root, &opts),
        Err(ImageError::DockerIgnore(_))
    ));
    let gpu = GpuUserspaceLayerConfig::new("1.0").with_ingest_options(opts);
    assert!(matches!(
        ingest_gpu_userspace_layer_from_dir(&store, &root, &gpu),
        Err(ImageError::InvalidPath(_))
    ));
}

#[test]
fn directory_ingest_resolves_the_spool_path_only_when_spilling() {
    use std::io::ErrorKind;

    let tmp = TempDir::new("unresolved-spool");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let root = tmp.path().join("src");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a"), b"x").unwrap();
    fs::write(tmp.path().join("plain"), b"").unwrap();
    for (spool, kind) in [
        (root.join("missing"), ErrorKind::NotFound),
        (tmp.path().join("plain/sub"), ErrorKind::NotADirectory),
    ] {
        let opts = IngestOptions::default().with_spool_dir(&spool);
        ingest_dir(&store, &root, ImageConfig::default(), &opts).unwrap();
        let opts = opts.with_small_file_memory_budget(0);
        let err = ingest_dir(&store, &root, ImageConfig::default(), &opts).unwrap_err();
        assert!(
            matches!(err, ImageError::Io(ref e) if e.kind() == kind),
            "{err:?}"
        );
        assert!(!spool.exists());
    }
}

/// A store that runs `hook` before it puts the 65,537-byte file of the tests below.
struct HookOnLargePut {
    store: LocalDirStore,
    hook: Box<dyn Fn() + Send + Sync>,
}

impl BlobStore for HookOnLargePut {
    fn put(
        &self,
        id: &rvisor_blob::BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        if data.len() == 65_537 {
            (self.hook)();
        }
        self.store.put(id, data)
    }

    fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.store.get(id)
    }

    fn get_range(
        &self,
        id: &rvisor_blob::BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.store.get_range(id, offset, len)
    }

    fn head(
        &self,
        id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.store.head(id)
    }

    fn delete(
        &self,
        id: &rvisor_blob::BlobId,
        version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.store.delete(id, version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.store.list(class)
    }
}

fn mtime_100() -> std::time::SystemTime {
    std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100)
}

fn set_mtime_100(dir: &Path) {
    fs::File::open(dir)
        .unwrap()
        .set_modified(mtime_100())
        .unwrap();
}

#[test]
fn directory_ingest_rejects_a_spool_that_appears_before_the_first_spill() {
    let tmp = TempDir::new("late-spool");
    let root = tmp.path().join("src");
    fs::create_dir_all(root.join("z")).unwrap();
    fs::write(root.join("a"), vec![0u8; 65_537]).unwrap();
    fs::write(root.join("b"), b"x").unwrap();
    let spool = root.join("z/spool");
    let late = spool.clone();
    let store = HookOnLargePut {
        store: LocalDirStore::open(tmp.path().join("store")).unwrap(),
        hook: Box::new(move || {
            fs::create_dir(&late).unwrap();
            set_mtime_100(&late);
        }),
    };
    let opts = IngestOptions::default()
        .with_spool_dir(&spool)
        .with_small_file_memory_budget(0);
    let res = ingest_dir(&store, &root, ImageConfig::default(), &opts);
    assert_eq!(
        fs::metadata(&spool).unwrap().modified().unwrap(),
        mtime_100()
    );
    assert!(matches!(res, Err(ImageError::InvalidPath(_))), "{res:?}");
}

#[cfg(unix)]
#[test]
fn directory_ingest_walks_the_source_it_resolved_when_a_link_to_it_moves() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("retarget");
    for side in ["old", "new"] {
        let src = tmp.path().join(side).join("src");
        fs::create_dir_all(src.join("z")).unwrap();
        fs::write(src.join("a"), vec![0u8; 65_537]).unwrap();
        fs::write(src.join("b"), side).unwrap();
        set_mtime_100(&src.join("z"));
    }
    let current = tmp.path().join("current");
    symlink(tmp.path().join("old"), &current).unwrap();
    let (new, next, link) = (
        tmp.path().join("new"),
        tmp.path().join("next"),
        current.clone(),
    );
    let store = HookOnLargePut {
        store: LocalDirStore::open(tmp.path().join("store")).unwrap(),
        hook: Box::new(move || {
            symlink(&new, &next).unwrap();
            fs::rename(&next, &link).unwrap();
        }),
    };
    // Inside the tree the link now names, outside the one being read.
    let opts = IngestOptions::default()
        .with_spool_dir(tmp.path().join("new/src/z"))
        .with_small_file_memory_budget(0);
    let res = ingest_dir(&store, &current.join("src"), ImageConfig::default(), &opts).unwrap();
    assert_eq!(fs::read_link(&current).unwrap(), tmp.path().join("new"));

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    let b = reader.resolve_path("/b").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, b).unwrap(), b"old");
    let z = reader.resolve_path("/z").unwrap().unwrap();
    assert_eq!(reader.getattr(z).unwrap().mtime_sec, 100);
}

#[test]
fn host_and_byte_sources_use_the_configured_packing_budget() {
    use rvisor_image::{
        GpuLayerEntry, GpuUserspaceLayerConfig, ingest_gpu_userspace_layer, ingest_single_binary,
    };

    let tmp = TempDir::new("host-spool");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    let path = root.join("binary");
    fs::write(&path, b"abc").unwrap();
    let missing = tmp.path().join("missing");
    for pack in [true, false] {
        let opts = IngestOptions::default()
            .with_spool_dir(&missing)
            .with_small_file_memory_budget(0)
            .with_pack_small_files(pack);
        let gpu = GpuUserspaceLayerConfig::new("1.0").with_ingest_options(opts.clone());
        for res in [
            ingest_dir(&store, &root, ImageConfig::default(), &opts),
            ingest_single_binary(&store, "/binary", b"abc", ImageConfig::default(), &opts),
            ingest_gpu_userspace_layer(
                &store,
                &[GpuLayerEntry::file_bytes("/binary", b"abc", 0o755)],
                &gpu,
            ),
            ingest_gpu_userspace_layer(
                &store,
                &[GpuLayerEntry::file_path("/binary", &path, 0o755)],
                &gpu,
            ),
        ] {
            if pack {
                assert!(
                    matches!(res, Err(ImageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound)
                );
            } else {
                res.unwrap();
            }
        }
    }
}
