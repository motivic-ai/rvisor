#![forbid(unsafe_code)]

//! Streaming byte, entry, and cross-layer inode budget tests across all `rvisor-image`
//! ingestion paths (`ingest_docker_save`, `ingest_oci_tar`, `ingest_oci_dir`,
//! `ingest_rootfs_tar`, `ingest_dir`, `ingest_single_binary`, and `OciRegistryClient::pull_image`).

use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use rvisor_blob::{MemoryStore, hex_encode};
use rvisor_image::{
    ImageConfig, ImageError, ImageRef, IngestOptions, OciRegistryClient, PullOptions,
    RegistryHttpTransport, RegistryRequest, RegistryResponse, ingest_dir, ingest_docker_save,
    ingest_oci_dir, ingest_oci_tar, ingest_rootfs_tar, ingest_single_binary,
};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// Test Helpers
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-budgets-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex_encode(&Sha256::digest(bytes)))
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

fn build_tar_files(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for &(path, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn build_tar_with_hardlinks(base_path: &str, data: &[u8], links: &[String]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    if !base_path.is_empty() {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        builder.append_data(&mut header, base_path, data).unwrap();
    }
    for link in links {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        builder.append_link(&mut header, link, "base.txt").unwrap();
    }
    builder.into_inner().unwrap()
}

/// Build a small gzip-compressed tar whose decompressed payload is `uncompressed_size` bytes of
/// zeros inside a single file `bomb.bin`.
fn build_gzip_bomb_layer(uncompressed_size: usize) -> Vec<u8> {
    let zeros = vec![0u8; uncompressed_size];
    let raw_tar = build_tar_files(&[("bomb.bin", &zeros)]);
    gzip_bytes(&raw_tar)
}

fn build_docker_save_tar(layers: &[Vec<u8>], extra_outer_files: &[(&str, &[u8])]) -> Vec<u8> {
    let config_json = br#"{"config":{"Cmd":["/bin/sh"]}}"#;
    let mut layer_names = Vec::with_capacity(layers.len());
    let mut outer_entries: Vec<(String, Vec<u8>)> = Vec::new();
    for (idx, layer) in layers.iter().enumerate() {
        let name = format!("layer{idx}.tar");
        layer_names.push(format!("\"{name}\""));
        outer_entries.push((name, layer.clone()));
    }
    let manifest = format!(
        r#"[{{"Config":"config.json","RepoTags":["test:latest"],"Layers":[{}]}}]"#,
        layer_names.join(",")
    );
    outer_entries.push(("config.json".into(), config_json.to_vec()));
    outer_entries.push(("manifest.json".into(), manifest.into_bytes()));
    for &(name, data) in extra_outer_files {
        outer_entries.push((name.to_owned(), data.to_vec()));
    }

    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in &outer_entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, data.as_slice())
            .unwrap();
    }
    builder.into_inner().unwrap()
}

struct OciLayoutFiles {
    blobs: HashMap<String, Vec<u8>>,
    manifest_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
    layout_bytes: Vec<u8>,
}

fn build_oci_layout(layers: &[Vec<u8>]) -> OciLayoutFiles {
    let mut blobs = HashMap::new();
    let config_bytes = br#"{"config":{"Cmd":["/bin/sh"]}}"#.to_vec();
    let config_digest = sha256_digest(&config_bytes);
    blobs.insert(config_digest.clone(), config_bytes.clone());

    let mut layer_descs = Vec::new();
    for layer in layers {
        let digest = sha256_digest(layer);
        layer_descs.push(format!(
            r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{digest}","size":{}}}"#,
            layer.len()
        ));
        blobs.insert(digest, layer.clone());
    }

    let manifest_bytes = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[{}]}}"#,
        config_bytes.len(),
        layer_descs.join(",")
    )
    .into_bytes();
    let manifest_digest = sha256_digest(&manifest_bytes);
    blobs.insert(manifest_digest.clone(), manifest_bytes.clone());

    let index_bytes = format!(
        r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{manifest_digest}","size":{}}}]}}"#,
        manifest_bytes.len()
    )
    .into_bytes();
    let layout_bytes = br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec();

    OciLayoutFiles {
        blobs,
        manifest_bytes,
        index_bytes,
        layout_bytes,
    }
}

fn write_oci_dir(dir: &Path, layout: &OciLayoutFiles) {
    fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
    fs::write(dir.join("oci-layout"), &layout.layout_bytes).unwrap();
    fs::write(dir.join("index.json"), &layout.index_bytes).unwrap();
    for (digest, bytes) in &layout.blobs {
        let hex = digest.strip_prefix("sha256:").unwrap();
        fs::write(dir.join("blobs/sha256").join(hex), bytes).unwrap();
    }
}

fn build_oci_tar(layout: &OciLayoutFiles, extra_outer_files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut append = |path: &str, data: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    };
    append("oci-layout", &layout.layout_bytes);
    append("index.json", &layout.index_bytes);
    for (digest, bytes) in &layout.blobs {
        let hex = digest.strip_prefix("sha256:").unwrap();
        append(&format!("blobs/sha256/{hex}"), bytes);
    }
    for &(name, data) in extra_outer_files {
        append(name, data);
    }
    builder.into_inner().unwrap()
}

/// In-memory OCI registry transport for testing `OciRegistryClient::pull_image` without sockets.
struct MockRegistryTransport {
    manifest_bytes: Vec<u8>,
    blobs: HashMap<String, Vec<u8>>,
}

impl RegistryHttpTransport for MockRegistryTransport {
    fn send(&self, req: RegistryRequest) -> Result<RegistryResponse, ImageError> {
        if req.url.contains("/manifests/") {
            return Ok(RegistryResponse {
                status: 200,
                headers: vec![(
                    "content-type".into(),
                    "application/vnd.oci.image.manifest.v1+json".into(),
                )],
                body: Box::new(Cursor::new(self.manifest_bytes.clone())),
            });
        }
        if let Some((_, digest)) = req.url.rsplit_once("/blobs/")
            && let Some(bytes) = self.blobs.get(digest)
        {
            return Ok(RegistryResponse {
                status: 200,
                headers: vec![("content-length".into(), bytes.len().to_string())],
                body: Box::new(Cursor::new(bytes.clone())),
            });
        }
        Ok(RegistryResponse {
            status: 404,
            headers: vec![],
            body: Box::new(Cursor::new(Vec::new())),
        })
    }
}

/// Counting `Read` wrapper to assert streaming enforcement stops early.
struct CountingReader<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn assert_invalid_archive_contains(res: Result<impl std::fmt::Debug, ImageError>, needle: &str) {
    let err = res.expect_err("expected budget refusal");
    match &err {
        ImageError::InvalidArchive(msg) => {
            assert!(
                msg.contains(needle),
                "expected InvalidArchive containing {needle:?}, got: {msg:?}"
            );
        }
        other => panic!("expected ImageError::InvalidArchive containing {needle:?}, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1. Option Validation
// ---------------------------------------------------------------------------

#[test]
fn zero_budgets_are_rejected_by_all_ingestors() {
    let store = MemoryStore::new();
    let layer = build_tar_files(&[("a", b"x")]);

    let cases = [
        (
            "max_archive_bytes",
            IngestOptions::default().with_max_archive_bytes(0),
        ),
        (
            "max_layer_uncompressed_bytes",
            IngestOptions::default().with_max_layer_uncompressed_bytes(0),
        ),
        (
            "max_layer_entries",
            IngestOptions::default().with_max_layer_entries(0),
        ),
        (
            "max_total_uncompressed_bytes",
            IngestOptions::default().with_max_total_uncompressed_bytes(0),
        ),
        (
            "max_total_inodes",
            IngestOptions::default().with_max_total_inodes(0),
        ),
    ];

    for (name, opts) in cases {
        assert_invalid_archive_contains(
            ingest_rootfs_tar(&store, Cursor::new(&layer), ImageConfig::default(), &opts),
            name,
        );
        assert_invalid_archive_contains(
            ingest_single_binary(&store, "/bin/app", b"x", ImageConfig::default(), &opts),
            name,
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Gzip Bomb Defense (Streaming `max_layer_uncompressed_bytes`)
// ---------------------------------------------------------------------------

#[test]
fn gzip_bomb_rejected_across_all_tar_ingestors() {
    let store = MemoryStore::new();
    // 4 MiB of zeros compresses to ~4 KiB.
    let bomb_gz = build_gzip_bomb_layer(4 * 1024 * 1024);
    assert!(
        bomb_gz.len() < 16 * 1024,
        "expected highly compressed gzip bomb, got {} bytes",
        bomb_gz.len()
    );

    let opts = IngestOptions::default().with_max_layer_uncompressed_bytes(64 * 1024);

    // 1. ingest_rootfs_tar
    assert_invalid_archive_contains(
        ingest_rootfs_tar(&store, Cursor::new(&bomb_gz), ImageConfig::default(), &opts),
        "max_layer_uncompressed_bytes",
    );

    // 2. ingest_docker_save
    let docker_save = build_docker_save_tar(std::slice::from_ref(&bomb_gz), &[]);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_layer_uncompressed_bytes",
    );

    // 3. ingest_oci_tar
    let layout = build_oci_layout(std::slice::from_ref(&bomb_gz));
    let oci_tar = build_oci_tar(&layout, &[]);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&oci_tar), &opts),
        "max_layer_uncompressed_bytes",
    );

    // 4. ingest_oci_dir
    let tmp = TempDir::new("oci-dir-bomb");
    write_oci_dir(tmp.path(), &layout);
    assert_invalid_archive_contains(
        ingest_oci_dir(&store, tmp.path(), &opts),
        "max_layer_uncompressed_bytes",
    );
}

#[test]
fn gzip_compressed_outer_archive_bomb_rejected_by_max_archive_bytes() {
    let store = MemoryStore::new();
    let big_file = vec![0u8; 2 * 1024 * 1024];
    let outer_raw = build_docker_save_tar(&[], &[("pad.bin", &big_file)]);
    let outer_gz = gzip_bytes(&outer_raw);
    assert!(outer_gz.len() < 16 * 1024);

    // Compressed outer archive is < 16 KiB, but decompressed outer tar is > 2 MiB.
    let opts = IngestOptions::default().with_max_archive_bytes(64 * 1024);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&outer_gz), &opts),
        "max_archive_bytes",
    );
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&outer_gz), &opts),
        "max_archive_bytes",
    );
}

// ---------------------------------------------------------------------------
// 3. `max_archive_bytes` Enforcement (Streaming + Metadata)
// ---------------------------------------------------------------------------

#[test]
fn max_archive_bytes_enforced_across_all_archive_ingestors() {
    let store = MemoryStore::new();
    let payload = vec![b'A'; 32 * 1024];
    let layer = build_tar_files(&[("data.bin", &payload)]);

    // 1. ingest_rootfs_tar: streaming read stops right around the budget.
    let bytes_read = Arc::new(AtomicU64::new(0));
    let reader = CountingReader {
        inner: Cursor::new(&layer),
        read: Arc::clone(&bytes_read),
    };
    let opts = IngestOptions::default().with_max_archive_bytes(4096);
    assert_invalid_archive_contains(
        ingest_rootfs_tar(&store, reader, ImageConfig::default(), &opts),
        "max_archive_bytes",
    );
    assert!(
        bytes_read.load(Ordering::Relaxed) <= 4097,
        "streaming reader should stop immediately at budget, read {} bytes",
        bytes_read.load(Ordering::Relaxed)
    );

    // Exact-fit rootfs tar succeeds.
    let exact_opts = IngestOptions::default().with_max_archive_bytes(layer.len() as u64);
    ingest_rootfs_tar(
        &store,
        Cursor::new(&layer),
        ImageConfig::default(),
        &exact_opts,
    )
    .expect("exact-fit max_archive_bytes should succeed");

    // 2. ingest_docker_save
    let docker_save = build_docker_save_tar(std::slice::from_ref(&layer), &[]);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_archive_bytes",
    );

    // 3. ingest_oci_tar
    let layout = build_oci_layout(std::slice::from_ref(&layer));
    let oci_tar = build_oci_tar(&layout, &[]);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&oci_tar), &opts),
        "max_archive_bytes",
    );

    // 4. ingest_oci_dir (layer blob file exceeds max_archive_bytes, metadata files are small)
    let tmp = TempDir::new("oci-dir-archive-bytes");
    write_oci_dir(tmp.path(), &layout);
    let dir_opts = IngestOptions::default().with_max_archive_bytes(8192);
    assert_invalid_archive_contains(
        ingest_oci_dir(&store, tmp.path(), &dir_opts),
        "max_archive_bytes",
    );
}

// ---------------------------------------------------------------------------
// 4. `max_layer_entries` Enforcement (Per-Layer and Outer Archive)
// ---------------------------------------------------------------------------

#[test]
fn max_layer_entries_enforced_on_layers_and_outer_archives() {
    let store = MemoryStore::new();
    let names: Vec<String> = (0..12).map(|i| format!("f{i}.txt")).collect();
    let file_refs: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
    let many_layer = build_tar_files(&file_refs);

    let opts = IngestOptions::default().with_max_layer_entries(10);

    // Per-layer entries across all 4 tar ingestors.
    assert_invalid_archive_contains(
        ingest_rootfs_tar(
            &store,
            Cursor::new(&many_layer),
            ImageConfig::default(),
            &opts,
        ),
        "max_layer_entries",
    );

    let docker_save = build_docker_save_tar(std::slice::from_ref(&many_layer), &[]);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_layer_entries",
    );

    let layout = build_oci_layout(std::slice::from_ref(&many_layer));
    let oci_tar = build_oci_tar(&layout, &[]);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&oci_tar), &opts),
        "max_layer_entries",
    );

    let tmp = TempDir::new("oci-dir-entries");
    write_oci_dir(tmp.path(), &layout);
    assert_invalid_archive_contains(
        ingest_oci_dir(&store, tmp.path(), &opts),
        "max_layer_entries",
    );

    // Outer archive entry count exceeded (with a tiny valid layer).
    let tiny_layer = build_tar_files(&[("ok.txt", b"ok")]);
    let extra_names: Vec<String> = (0..12).map(|i| format!("junk{i}.txt")).collect();
    let extra_refs: Vec<(&str, &[u8])> = extra_names
        .iter()
        .map(|n| (n.as_str(), &b"j"[..]))
        .collect();

    let big_outer_docker = build_docker_save_tar(std::slice::from_ref(&tiny_layer), &extra_refs);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&big_outer_docker), &opts),
        "max_layer_entries",
    );

    let tiny_layout = build_oci_layout(std::slice::from_ref(&tiny_layer));
    let big_outer_oci = build_oci_tar(&tiny_layout, &extra_refs);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&big_outer_oci), &opts),
        "max_layer_entries",
    );
}

// ---------------------------------------------------------------------------
// 5. Cross-Layer `max_total_uncompressed_bytes` Enforcement
// ---------------------------------------------------------------------------

#[test]
fn cross_layer_total_uncompressed_bytes_enforced_everywhere_including_pull() {
    let store = MemoryStore::new();
    // 3 layers, each ~10 KiB uncompressed (~8 KiB file + tar headers).
    // Per-layer cap is 32 KiB (each layer fits easily), but total cap is 20 KiB (3 layers > 20 KiB).
    let data = vec![b'Z'; 8 * 1024];
    let l1 = gzip_bytes(&build_tar_files(&[("a.bin", &data)]));
    let l2 = gzip_bytes(&build_tar_files(&[("b.bin", &data)]));
    let l3 = gzip_bytes(&build_tar_files(&[("c.bin", &data)]));
    let layers = vec![l1, l2, l3];

    let opts = IngestOptions::default()
        .with_max_layer_uncompressed_bytes(32 * 1024)
        .with_max_total_uncompressed_bytes(20 * 1024);

    // 1. ingest_docker_save
    let docker_save = build_docker_save_tar(&layers, &[]);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_total_uncompressed_bytes",
    );

    // 2. ingest_oci_tar
    let layout = build_oci_layout(&layers);
    let oci_tar = build_oci_tar(&layout, &[]);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&oci_tar), &opts),
        "max_total_uncompressed_bytes",
    );

    // 3. ingest_oci_dir
    let tmp = TempDir::new("oci-dir-total-bytes");
    write_oci_dir(tmp.path(), &layout);
    assert_invalid_archive_contains(
        ingest_oci_dir(&store, tmp.path(), &opts),
        "max_total_uncompressed_bytes",
    );

    // 4. OciRegistryClient::pull_image (cold pull AND cached-layer pull!)
    let transport = Arc::new(MockRegistryTransport {
        manifest_bytes: layout.manifest_bytes.clone(),
        blobs: layout.blobs.clone(),
    });
    let client = OciRegistryClient::with_transport(transport);
    let img_ref = ImageRef::parse("localhost:5000/test/totalbytes:v1").unwrap();

    // Cold pull with tight cross-layer total budget fails.
    assert_invalid_archive_contains(
        client.pull_image(
            &store,
            &img_ref,
            &PullOptions::default()
                .with_insecure_http(true)
                .with_ingest(opts.clone()),
        ),
        "max_total_uncompressed_bytes",
    );

    // Warm the layer cache with a generous budget.
    let pulled = client
        .pull_image(
            &store,
            &img_ref,
            &PullOptions::default().with_insecure_http(true),
        )
        .expect("generous pull should succeed");
    assert_eq!(pulled.pull_stats.layers_total, 3);

    // Second pull hits the layer cache, and MUST STILL enforce `max_total_uncompressed_bytes`!
    assert_invalid_archive_contains(
        client.pull_image(
            &store,
            &img_ref,
            &PullOptions::default()
                .with_insecure_http(true)
                .with_ingest(opts),
        ),
        "max_total_uncompressed_bytes",
    );
}

// ---------------------------------------------------------------------------
// 6. Cross-Layer `max_total_inodes` Enforcement (Including Pull)
// ---------------------------------------------------------------------------

#[test]
fn cross_layer_total_inodes_enforced_everywhere_including_pull() {
    let store = MemoryStore::new();
    // 3 layers, each creating 6 files (6 < max_layer_entries=20, 6 < max_total_inodes=15),
    // but combined = 1 (root) + 18 = 19 inodes > max_total_inodes=15.
    let make_layer = |prefix: &str| {
        let names: Vec<String> = (0..6).map(|i| format!("{prefix}_{i}.txt")).collect();
        let refs: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"ok"[..])).collect();
        gzip_bytes(&build_tar_files(&refs))
    };
    let layers = vec![make_layer("l1"), make_layer("l2"), make_layer("l3")];

    let opts = IngestOptions::default()
        .with_max_layer_entries(20)
        .with_max_total_inodes(15);

    // 1. ingest_docker_save
    let docker_save = build_docker_save_tar(&layers, &[]);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_total_inodes",
    );

    // 2. ingest_oci_tar
    let layout = build_oci_layout(&layers);
    let oci_tar = build_oci_tar(&layout, &[]);
    assert_invalid_archive_contains(
        ingest_oci_tar(&store, Cursor::new(&oci_tar), &opts),
        "max_total_inodes",
    );

    // 3. ingest_oci_dir
    let tmp = TempDir::new("oci-dir-total-inodes");
    write_oci_dir(tmp.path(), &layout);
    assert_invalid_archive_contains(
        ingest_oci_dir(&store, tmp.path(), &opts),
        "max_total_inodes",
    );

    // 4. OciRegistryClient::pull_image (cold AND cached)
    let transport = Arc::new(MockRegistryTransport {
        manifest_bytes: layout.manifest_bytes.clone(),
        blobs: layout.blobs.clone(),
    });
    let client = OciRegistryClient::with_transport(transport);
    let img_ref = ImageRef::parse("localhost:5000/test/inodes:v1").unwrap();

    assert_invalid_archive_contains(
        client.pull_image(
            &store,
            &img_ref,
            &PullOptions::default()
                .with_insecure_http(true)
                .with_ingest(opts.clone()),
        ),
        "max_total_inodes",
    );

    // Exact-fit budget (1 root + 18 files = 19) succeeds and warms layer cache.
    let exact_opts = IngestOptions::default()
        .with_max_layer_entries(20)
        .with_max_total_inodes(19);
    let pulled = client
        .pull_image(
            &store,
            &img_ref,
            &PullOptions::default()
                .with_insecure_http(true)
                .with_ingest(exact_opts),
        )
        .expect("exact-fit max_total_inodes should succeed");
    assert_eq!(pulled.ingest_stats.inode_count, 19);

    // Cached pull with tighter inode budget still fails.
    assert_invalid_archive_contains(
        client.pull_image(
            &store,
            &img_ref,
            &PullOptions::default()
                .with_insecure_http(true)
                .with_ingest(opts),
        ),
        "max_total_inodes",
    );
}

// ---------------------------------------------------------------------------
// 7. Whiteout Churn & Hardlink Churn Defense
// ---------------------------------------------------------------------------

#[test]
fn whiteout_churn_cannot_bypass_inode_memory_budget() {
    let store = MemoryStore::new();
    // Layer 1 creates 10 files in `d/`.
    // Layer 2 opaque-whiteouts `d/` and creates 10 new files.
    // Layer 3 opaque-whiteouts `d/` and creates 10 new files.
    // Live inodes never exceed 12 (root + d + 10 files), but total allocated nodes = 32 > 20.
    let make_churn_layer = |prefix: &str, with_opaque: bool| {
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        if with_opaque {
            entries.push(("d/.wh..wh..opq".into(), Vec::new()));
        }
        for i in 0..10 {
            entries.push((format!("d/{prefix}_{i}.txt"), b"churn".to_vec()));
        }
        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        build_tar_files(&refs)
    };

    let layers = vec![
        make_churn_layer("a", false),
        make_churn_layer("b", true),
        make_churn_layer("c", true),
    ];
    let docker_save = build_docker_save_tar(&layers, &[]);

    let opts = IngestOptions::default().with_max_total_inodes(20);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_total_inodes",
    );
}

#[test]
fn hardlink_churn_cannot_bypass_inode_budget() {
    let store = MemoryStore::new();
    // Layer 1 creates 1 file + 8 hardlinks.
    // Layer 2 creates 8 more hardlinks to the same file.
    // Layer 3 creates 8 more hardlinks to the same file.
    // Unique inodes = 2 (root + base.txt), but total dirents = 25 > max_total_inodes=20.
    let l1_links: Vec<String> = (0..8).map(|i| format!("h1_{i}")).collect();
    let l2_links: Vec<String> = (0..8).map(|i| format!("h2_{i}")).collect();
    let l3_links: Vec<String> = (0..8).map(|i| format!("h3_{i}")).collect();

    let layers = vec![
        build_tar_with_hardlinks("base.txt", b"hello", &l1_links),
        build_tar_with_hardlinks("", b"", &l2_links),
        build_tar_with_hardlinks("", b"", &l3_links),
    ];
    let docker_save = build_docker_save_tar(&layers, &[]);

    let opts = IngestOptions::default().with_max_total_inodes(20);
    assert_invalid_archive_contains(
        ingest_docker_save(&store, Cursor::new(&docker_save), &opts),
        "max_total_inodes",
    );
}

// ---------------------------------------------------------------------------
// 8. Host Directory (`ingest_dir`) & `ingest_single_binary` Budgets
// ---------------------------------------------------------------------------

#[test]
fn ingest_dir_enforces_inodes_bytes_and_entries_budgets() {
    let store = MemoryStore::new();
    let tmp = TempDir::new("host-dir");
    fs::create_dir_all(tmp.path().join("sub")).unwrap();
    for i in 0..5 {
        fs::write(tmp.path().join(format!("sub/f{i}.bin")), vec![b'x'; 1024]).unwrap();
    }
    // Tree has: root + sub + 5 files = 7 inodes, 6 entries (sub + 5 files), 5120 bytes.

    // 1. max_total_inodes
    let opts_inodes = IngestOptions::default().with_max_total_inodes(6);
    assert_invalid_archive_contains(
        ingest_dir(&store, tmp.path(), ImageConfig::default(), &opts_inodes),
        "max_total_inodes",
    );

    // 2. max_layer_entries
    let opts_entries = IngestOptions::default().with_max_layer_entries(5);
    assert_invalid_archive_contains(
        ingest_dir(&store, tmp.path(), ImageConfig::default(), &opts_entries),
        "max_layer_entries",
    );

    // 3. max_total_uncompressed_bytes
    let opts_total_bytes = IngestOptions::default().with_max_total_uncompressed_bytes(4096);
    assert_invalid_archive_contains(
        ingest_dir(
            &store,
            tmp.path(),
            ImageConfig::default(),
            &opts_total_bytes,
        ),
        "max_total_uncompressed_bytes",
    );

    // 4. max_layer_uncompressed_bytes
    let opts_layer_bytes = IngestOptions::default().with_max_layer_uncompressed_bytes(4096);
    assert_invalid_archive_contains(
        ingest_dir(
            &store,
            tmp.path(),
            ImageConfig::default(),
            &opts_layer_bytes,
        ),
        "max_layer_uncompressed_bytes",
    );

    // Exact-fit budgets succeed!
    let exact = IngestOptions::default()
        .with_max_total_inodes(7)
        .with_max_layer_entries(6)
        .with_max_layer_uncompressed_bytes(5120)
        .with_max_total_uncompressed_bytes(5120);
    let res = ingest_dir(&store, tmp.path(), ImageConfig::default(), &exact)
        .expect("exact-fit ingest_dir should succeed");
    assert_eq!(res.stats.inode_count, 7);
    assert_eq!(res.stats.logical_bytes, 5120);
}

#[test]
fn ingest_single_binary_enforces_inode_and_byte_budgets() {
    let store = MemoryStore::new();
    let bin = vec![0x7f; 2048];
    // `/usr/bin/app` needs 4 inodes: `/`, `usr`, `bin`, `app`.
    assert_invalid_archive_contains(
        ingest_single_binary(
            &store,
            "/usr/bin/app",
            &bin,
            ImageConfig::default(),
            &IngestOptions::default().with_max_total_inodes(3),
        ),
        "max_total_inodes",
    );
    assert_invalid_archive_contains(
        ingest_single_binary(
            &store,
            "/usr/bin/app",
            &bin,
            ImageConfig::default(),
            &IngestOptions::default().with_max_layer_uncompressed_bytes(1024),
        ),
        "max_layer_uncompressed_bytes",
    );
    assert_invalid_archive_contains(
        ingest_single_binary(
            &store,
            "/usr/bin/app",
            &bin,
            ImageConfig::default(),
            &IngestOptions::default().with_max_total_uncompressed_bytes(1024),
        ),
        "max_total_uncompressed_bytes",
    );
    let ok = ingest_single_binary(
        &store,
        "/usr/bin/app",
        &bin,
        ImageConfig::default(),
        &IngestOptions::default()
            .with_max_total_inodes(4)
            .with_max_layer_uncompressed_bytes(2048)
            .with_max_total_uncompressed_bytes(2048),
    )
    .expect("exact-fit single binary should succeed");
    assert_eq!(ok.stats.inode_count, 4);
}
