use std::sync::Arc;

use rvisor_blob::{BlobStore, MemoryStore, hash_data};
use rvisor_image::ImageReader;
use sha2::{Digest, Sha256};

use crate::oci::{
    OciBlobRecord, OciErrorCode, OciRegistry, OciRegistryConfig, WorkspaceTokenAuthenticator,
    format_sha256_digest,
};
use crate::registry::ManifestRegistry;
use crate::state::validate_object_name;

use super::{
    MEDIA_TYPE_DOCKER_MANIFEST_V2, MEDIA_TYPE_OCI_INDEX, MEDIA_TYPE_OCI_MANIFEST,
    oci_named_image_name, put_and_ingest_manifest,
};

fn sha256_str(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let out: [u8; 32] = h.finalize().into();
    format_sha256_digest(&out)
}

/// Build a minimal valid POSIX ustar archive containing a single regular file.
fn build_single_file_tar(path: &str, content: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    let mut hdr = [0u8; 512];
    let name_bytes = path.as_bytes();
    hdr[..name_bytes.len()].copy_from_slice(name_bytes);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", content.len());
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let checksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let cksum_str = format!("{checksum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum_str.as_bytes());

    tar.extend_from_slice(&hdr);
    tar.extend_from_slice(content);
    let pad = (512 - (content.len() % 512)) % 512;
    tar.resize(tar.len() + pad, 0);
    tar.resize(tar.len() + 1024, 0);
    tar
}

fn test_registry(dir: &std::path::Path) -> (Arc<MemoryStore>, Arc<ManifestRegistry>, OciRegistry) {
    let blob_store = Arc::new(MemoryStore::new());
    let manifest_reg = Arc::new(ManifestRegistry::open(dir.join("state")).expect("open registry"));
    let auth = Arc::new(WorkspaceTokenAuthenticator::with_system_clock(
        [0x11u8; 32],
        300,
    ));
    let mut cfg = OciRegistryConfig::new(
        Arc::clone(&blob_store) as Arc<dyn BlobStore>,
        Arc::clone(&manifest_reg),
        dir.join("staging"),
    );
    cfg.disk_cache_dir = Some(dir.join("disk-cache"));
    let oci = OciRegistry::new(cfg, auth).expect("oci registry");
    (blob_store, manifest_reg, oci)
}

fn seed_blob(oci: &OciRegistry, tenant_id: u64, repo: &str, data: &[u8]) -> String {
    let digest = sha256_str(data);
    let blob_id = hash_data(data);
    oci.blob_store.put(&blob_id, data).expect("put blob");
    let mut guard = oci.store.write().unwrap();
    guard.blobs.insert(
        (tenant_id, digest.clone()),
        OciBlobRecord {
            blob_id,
            size: data.len() as u64,
            media_type: None,
        },
    );
    guard
        .repo_blobs
        .insert((tenant_id, repo.to_owned(), digest.clone()));
    digest
}

#[test]
fn oci_named_image_name_always_validates() {
    let cases = [
        ("acme/web", "latest"),
        ("acme/team/service", "v1.2.3-rc_1"),
        ("repo", "v1..2"),
        ("a/b/c", "_leading"),
        (
            "very-long-org/very-long-team/very-long-service-name-segment-one/segment-two/segment-three",
            "release-2026-12-05-build-1234567890-abcdef1234567890",
        ),
    ];
    for (repo, tag) in cases {
        let name = oci_named_image_name(repo, tag);
        validate_object_name(&name, "image name")
            .unwrap_or_else(|e| panic!("name '{name}' from ({repo}, {tag}) failed: {e}"));
        assert!(name.len() <= 128);
    }
    assert_eq!(oci_named_image_name("acme/web", "v1"), "acme--web__v1");
}

#[test]
fn ingest_oci_manifest_binds_named_image_and_builds_erofs_and_ext4() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (blob_store, manifest_reg, oci) = test_registry(dir.path());

    let cfg_json = br#"{"architecture":"amd64","os":"linux","config":{"Env":["FOO=bar"],"Cmd":["/bin/hello"],"WorkingDir":"/app"}}"#;
    let layer_tar = build_single_file_tar("app/hello.txt", b"hello from oci");

    let cfg_digest = seed_blob(&oci, 42, "acme/demo", cfg_json);
    let layer_digest = seed_blob(&oci, 42, "acme/demo", &layer_tar);

    let manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        cfg_json.len(),
        layer_tar.len(),
    );

    let outcome = put_and_ingest_manifest(
        &oci,
        42,
        "acme/demo",
        "v1",
        Some(MEDIA_TYPE_OCI_MANIFEST),
        manifest.as_bytes(),
    )
    .expect("ingest manifest");

    let image_id = outcome.image_blob_id.expect("image_blob_id");
    assert_eq!(outcome.named_image_name.as_deref(), Some("acme--demo__v1"));

    // Verify named_registry binding.
    let named = manifest_reg
        .get_named_image(42, "acme--demo__v1")
        .expect("named image registered");
    assert_eq!(named.image_blob, image_id);

    // Verify ImageReader reads back the file and config.
    let reader = ImageReader::load(blob_store.as_ref(), &image_id).expect("load image");
    assert_eq!(reader.config().working_dir, "/app");
    assert_eq!(reader.config().cmd, vec!["/bin/hello".to_owned()]);
    let ino = reader
        .resolve_path("/app/hello.txt")
        .expect("resolve")
        .expect("file exists");
    let content = reader
        .read_file(blob_store.as_ref(), ino)
        .expect("read file");
    assert_eq!(content, b"hello from oci");

    // Verify lazy EROFS lower cache (first builds, second hits cache).
    let lower1 = oci
        .ensure_erofs_lower(42, "acme/demo", "v1")
        .expect("first erofs build");
    assert!(lower1.built);
    let lower2 = oci
        .ensure_erofs_lower(42, "acme/demo", "v1")
        .expect("second erofs hit");
    assert!(!lower2.built);
    assert_eq!(lower1.path, lower2.path);

    // Verify lazy ext4 disk cache.
    let ext4_1 = oci
        .ensure_ext4_disk(42, "acme/demo", "v1", 4 * 1024 * 1024)
        .expect("first ext4 build");
    let ext4_2 = oci
        .ensure_ext4_disk(42, "acme/demo", "v1", 4 * 1024 * 1024)
        .expect("second ext4 hit");
    assert_eq!(ext4_1, ext4_2);
    assert_eq!(
        std::fs::metadata(&ext4_1).expect("ext4 meta").len(),
        4 * 1024 * 1024
    );
}

#[test]
fn missing_blob_and_manifest_list_handling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_blob_store, _manifest_reg, oci) = test_registry(dir.path());

    // Missing config/layer blobs -> MANIFEST_BLOB_UNKNOWN.
    let missing_digest = sha256_str(b"does-not-exist");
    let bad_manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_DOCKER_MANIFEST_V2}\",\"config\":{{\"mediaType\":\"application/vnd.docker.container.image.v1+json\",\"digest\":\"{missing_digest}\",\"size\":10}},\"layers\":[]}}"
    );
    let err = put_and_ingest_manifest(
        &oci,
        1,
        "acme/missing",
        "latest",
        Some(MEDIA_TYPE_DOCKER_MANIFEST_V2),
        bad_manifest.as_bytes(),
    )
    .expect_err("missing blob must fail");
    assert_eq!(err.code, OciErrorCode::ManifestBlobUnknown);

    // Push a valid child manifest by digest, then push an OCI Image Index referencing it.
    let cfg_json = br#"{"architecture":"amd64","os":"linux","config":{}}"#;
    let layer_tar = build_single_file_tar("etc/tag", b"ok");
    let cfg_digest = seed_blob(&oci, 1, "acme/multi", cfg_json);
    let layer_digest = seed_blob(&oci, 1, "acme/multi", &layer_tar);
    let child_manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_DOCKER_MANIFEST_V2}\",\"config\":{{\"mediaType\":\"application/vnd.docker.container.image.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.docker.image.rootfs.diff.tar\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        cfg_json.len(),
        layer_tar.len(),
    );
    let child_digest = sha256_str(child_manifest.as_bytes());
    let child_out = put_and_ingest_manifest(
        &oci,
        1,
        "acme/multi",
        &child_digest,
        Some(MEDIA_TYPE_DOCKER_MANIFEST_V2),
        child_manifest.as_bytes(),
    )
    .expect("child manifest");
    assert!(child_out.image_blob_id.is_some());

    let index_json = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_INDEX}\",\"manifests\":[{{\"mediaType\":\"{MEDIA_TYPE_DOCKER_MANIFEST_V2}\",\"digest\":\"{child_digest}\",\"size\":{},\"platform\":{{\"architecture\":\"amd64\",\"os\":\"linux\"}}}}]}}",
        child_manifest.len(),
    );
    let idx_out = put_and_ingest_manifest(
        &oci,
        1,
        "acme/multi",
        "multi-v1",
        Some(MEDIA_TYPE_OCI_INDEX),
        index_json.as_bytes(),
    )
    .expect("index manifest");
    assert_eq!(idx_out.image_blob_id, child_out.image_blob_id);
    assert_eq!(
        idx_out.named_image_name.as_deref(),
        Some("acme--multi__multi-v1")
    );
}
