#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_image::{
    GpuDeviceNodeSpec, GpuLayerEntry, GpuUserspaceLayerConfig, IMAGE_HEADER_LEN, IMAGE_MAGIC,
    IMAGE_VERSION, ImageConfig, ImageDirent, ImageError, ImageIndex, ImageInode, ImageInodeId,
    ImageReader, ImageXattr, IngestOptions, InodeKind, MAX_TOTAL_XATTR_BYTES_PER_IMAGE,
    MAX_XATTR_NAME_LEN, MAX_XATTR_VALUE_LEN, MAX_XATTRS_PER_INODE, ROOT_INODE_ID,
    XATTR_SECURITY_CAPABILITY, encode_linux_rdev, ingest_gpu_userspace_layer,
    ingest_gpu_userspace_layer_from_dir, ingest_oci_tar, ingest_rootfs_tar,
};
use sha2::{Digest as _, Sha256};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-image-xattr-gpu-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Build a single PAX extended-header record: `"<len> <key>=<value>\n"` supporting arbitrary
/// non-UTF-8 binary values.
fn build_pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
    // Length includes decimal digits of length itself, space, key, '=', value, and '\n'.
    let fixed = 1 + key.len() + 1 + value.len() + 1;
    let mut digits = 1usize;
    loop {
        let total = digits + fixed;
        let actual_digits = total.to_string().len();
        if actual_digits == digits {
            let mut rec = Vec::with_capacity(total);
            rec.extend_from_slice(total.to_string().as_bytes());
            rec.push(b' ');
            rec.extend_from_slice(key);
            rec.push(b'=');
            rec.extend_from_slice(value);
            rec.push(b'\n');
            debug_assert_eq!(rec.len(), total);
            return rec;
        }
        digits = actual_digits;
    }
}

/// Append a regular file entry with optional raw PAX records to a `tar::Builder`.
fn append_tar_file_with_pax<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    mode: u32,
    data: &[u8],
    pax_records: &[(&[u8], &[u8])],
) {
    if !pax_records.is_empty() {
        let mut pax_body = Vec::new();
        for &(k, v) in pax_records {
            pax_body.extend_from_slice(&build_pax_record(k, v));
        }
        let mut pax_hdr = tar::Header::new_ustar();
        pax_hdr.set_entry_type(tar::EntryType::XHeader);
        pax_hdr.set_size(pax_body.len() as u64);
        pax_hdr.set_mode(0o644);
        pax_hdr.set_cksum();
        builder
            .append_data(&mut pax_hdr, "PaxHeaders.0/entry", pax_body.as_slice())
            .expect("append pax header");
    }

    let mut hdr = tar::Header::new_gnu();
    hdr.set_entry_type(tar::EntryType::Regular);
    hdr.set_size(data.len() as u64);
    hdr.set_mode(mode);
    hdr.set_mtime(1_700_000_000);
    hdr.set_cksum();
    builder
        .append_data(&mut hdr, path, data)
        .expect("append regular file");
}

/// Build an OCI Image Layout tarball containing the given raw layer tarballs.
fn build_oci_layout_tar(layers: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut builder = tar::Builder::new(&mut out);

    let add_blob = |b: &mut tar::Builder<&mut Vec<u8>>, bytes: &[u8]| -> (String, usize) {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        let path = format!("blobs/sha256/{hex}");
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Regular);
        hdr.set_size(bytes.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        b.append_data(&mut hdr, &path, bytes).expect("append blob");
        (format!("sha256:{hex}"), bytes.len())
    };

    let oci_layout = br#"{"imageLayoutVersion":"1.0.0"}"#;
    let mut layout_hdr = tar::Header::new_gnu();
    layout_hdr.set_size(oci_layout.len() as u64);
    layout_hdr.set_mode(0o644);
    layout_hdr.set_cksum();
    builder
        .append_data(&mut layout_hdr, "oci-layout", oci_layout.as_slice())
        .expect("append oci-layout");

    let mut layer_descriptors = Vec::new();
    let mut diff_ids = Vec::new();
    for layer in layers {
        let (digest, size) = add_blob(&mut builder, layer);
        diff_ids.push(format!("\"{digest}\""));
        layer_descriptors.push(format!(
            r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"{digest}","size":{size}}}"#
        ));
    }

    let config_json = format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":[{}]}}}}"#,
        diff_ids.join(",")
    );
    let (cfg_digest, cfg_size) = add_blob(&mut builder, config_json.as_bytes());

    let manifest_json = format!(
        r#"{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{cfg_digest}","size":{cfg_size}}},"layers":[{}]}}"#,
        layer_descriptors.join(",")
    );
    let (manifest_digest, manifest_size) = add_blob(&mut builder, manifest_json.as_bytes());

    let index_json = format!(
        r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{manifest_digest}","size":{manifest_size}}}]}}"#
    );
    let mut idx_hdr = tar::Header::new_gnu();
    idx_hdr.set_size(index_json.len() as u64);
    idx_hdr.set_mode(0o644);
    idx_hdr.set_cksum();
    builder
        .append_data(&mut idx_hdr, "index.json", index_json.as_bytes())
        .expect("append index.json");

    builder.finish().expect("finish oci tar");
    drop(builder);
    out
}

fn minimal_two_inode_index() -> ImageIndex {
    ImageIndex {
        config: ImageConfig::default(),
        refs: Vec::new(),
        inodes: vec![
            ImageInode {
                id: ROOT_INODE_ID,
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 1,
            },
            ImageInode {
                id: ImageInodeId(2),
                kind: InodeKind::Regular,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 0,
            },
        ],
        dirents: vec![ImageDirent {
            name_offset: 0,
            name_len: 4,
            child: ImageInodeId(2),
            kind: InodeKind::Regular,
        }],
        extents: Vec::new(),
        string_pool: b"ping".to_vec(),
        xattrs: BTreeMap::new(),
    }
}

/// 1. v2-only encoding: an image with zero xattrs always encodes as `IMAGE_VERSION` (`2`)
///    with a 4-byte zero xattrs section, and legacy v1 payloads are rejected with
///    `ImageError::UnsupportedVersion(1)`.
#[test]
fn v2_only_zero_xattr_encoding_and_v1_rejected() {
    let index = minimal_two_inode_index();
    let payload = index.encode_payload().expect("encode v2 payload");

    // Version field in header MUST always be IMAGE_VERSION (2).
    assert_eq!(&payload[0..4], &IMAGE_MAGIC);
    let version = u16::from_le_bytes([payload[4], payload[5]]);
    let flags = u16::from_le_bytes([payload[6], payload[7]]);
    assert_eq!(version, IMAGE_VERSION);
    assert_eq!(flags, 0);

    // Exact expected v2 payload length:
    // 32 (header) + 2*64 (inodes) + 1*16 (dirents) + 0 (extents) + 4 (string_pool)
    // + 20 (empty config) + 4 (empty xattrs count = 0u32).
    let expected_v2_len = IMAGE_HEADER_LEN + 2 * 64 + 16 + 4 + 20 + 4;
    assert_eq!(payload.len(), expected_v2_len);
    assert_eq!(&payload[payload.len() - 4..], &0u32.to_le_bytes());

    // Legacy v1 payload (version=1, no trailing xattrs section) MUST be rejected.
    let mut legacy_v1 = payload[..payload.len() - 4].to_vec();
    legacy_v1[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        ImageIndex::decode_payload(Vec::new(), &legacy_v1),
        Err(ImageError::UnsupportedVersion(1))
    ));

    // Decode the v2 payload and verify empty xattrs via ImageReader.
    let decoded = ImageIndex::decode_payload(Vec::new(), &payload).expect("decode v2");
    assert_eq!(decoded, index);
    assert!(!decoded.has_xattrs());

    let tmp = TempDir::new("v2-empty-xattrs");
    let store = LocalDirStore::open(&tmp.path).expect("open store");
    let env = decoded.to_envelope().expect("to_envelope");
    let (image_id, _) = store.put_index(&env).expect("put_index");
    let reader = ImageReader::load(&store, &image_id).expect("load");
    assert!(reader.xattrs(ROOT_INODE_ID).unwrap().is_empty());
    assert!(reader.xattrs(ImageInodeId(2)).unwrap().is_empty());
    assert_eq!(
        reader
            .get_xattr(ImageInodeId(2), XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert!(matches!(
        reader.xattrs(ImageInodeId(99)),
        Err(ImageError::InodeNotFound(ImageInodeId(99)))
    ));
}

/// 2. `security.capability` (binary Linux v2 `vfs_cap_data` with non-UTF-8 bytes) and
///    `LIBARCHIVE.xattr.user.test` round-trip through PAX tar ingest and RVIM v2.
#[test]
fn security_capability_and_binary_xattrs_round_trip() {
    let tmp = TempDir::new("pax-xattrs");
    let store = LocalDirStore::open(&tmp.path).expect("open store");

    // 20-byte Linux v2 `vfs_cap_data` with CAP_NET_RAW (bit 13) + non-UTF-8 high bytes.
    let mut cap_v2 = Vec::with_capacity(20);
    cap_v2.extend_from_slice(&0x0200_0001u32.to_le_bytes()); // VFS_CAP_REVISION_2 | EFFECTIVE
    cap_v2.extend_from_slice(&0x0000_2000u32.to_le_bytes()); // permitted[0] = CAP_NET_RAW
    cap_v2.extend_from_slice(&0x0000_0000u32.to_le_bytes()); // inheritable[0]
    cap_v2.extend_from_slice(&0xfffe_8081u32.to_le_bytes()); // permitted[1] (non-UTF-8 bytes!)
    cap_v2.extend_from_slice(&0x0000_0000u32.to_le_bytes()); // inheritable[1]
    assert_eq!(cap_v2.len(), 20);
    assert!(std::str::from_utf8(&cap_v2).is_err());

    let libarchive_val: &[u8] = &[0x00, 0xff, 0x80, b'o', b'k', 0xfe];

    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        append_tar_file_with_pax(
            &mut builder,
            "bin/ping",
            0o755,
            b"ELF-ping-stub",
            &[
                (b"LIBARCHIVE.xattr.user.test", libarchive_val),
                (b"SCHILY.xattr.security.capability", &cap_v2),
            ],
        );
        builder.finish().expect("finish tar");
    }

    let res = ingest_rootfs_tar(
        &store,
        tar_bytes.as_slice(),
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ingest rootfs tar with PAX xattrs");

    // Verify wire payload uses RVIM version 2.
    let env = store.get_index(&res.image_id).expect("get_index");
    assert_eq!(
        u16::from_le_bytes([env.payload[4], env.payload[5]]),
        IMAGE_VERSION
    );

    let reader = ImageReader::load(&store, &res.image_id).expect("load reader");
    let ping_ino = reader
        .resolve_path("/bin/ping")
        .unwrap()
        .expect("/bin/ping exists");

    assert_eq!(
        reader
            .get_xattr(ping_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        Some(cap_v2.as_slice())
    );
    assert_eq!(
        reader.get_xattr(ping_ino, b"user.test").unwrap(),
        Some(libarchive_val)
    );
    assert_eq!(reader.get_xattr(ping_ino, b"user.missing").unwrap(), None);

    // Xattrs must be returned in strictly ascending canonical name order.
    let all = reader.xattrs(ping_ino).unwrap();
    assert_eq!(
        all,
        &[
            ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap_v2),
            ImageXattr::new(b"user.test", libarchive_val),
        ]
    );
}

/// 3. Multi-layer OCI xattr override & whiteout semantics.
#[test]
fn multi_layer_oci_xattr_override_and_whiteout() {
    let tmp = TempDir::new("oci-xattrs");
    let store = LocalDirStore::open(&tmp.path).expect("open store");

    let cap_bytes = vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00];

    // Layer 1: /bin/ping (with capability), /bin/keep (with user.keep), /bin/gone (with capability)
    let mut layer1 = Vec::new();
    {
        let mut b = tar::Builder::new(&mut layer1);
        append_tar_file_with_pax(
            &mut b,
            "bin/ping",
            0o755,
            b"ping-v1",
            &[(b"SCHILY.xattr.security.capability", &cap_bytes)],
        );
        append_tar_file_with_pax(
            &mut b,
            "bin/keep",
            0o755,
            b"keep-v1",
            &[(b"LIBARCHIVE.xattr.user.keep", b"stay")],
        );
        append_tar_file_with_pax(
            &mut b,
            "bin/gone",
            0o755,
            b"gone-v1",
            &[(b"SCHILY.xattr.security.capability", &cap_bytes)],
        );
        b.finish().expect("finish layer1");
    }

    // Layer 2:
    // - replaces /bin/ping WITHOUT xattrs -> capability must be cleared
    // - creates /bin/tool WITH user.tool -> must be preserved
    // - whiteouts /bin/gone -> file and xattrs removed
    let mut layer2 = Vec::new();
    {
        let mut b = tar::Builder::new(&mut layer2);
        append_tar_file_with_pax(&mut b, "bin/ping", 0o755, b"ping-v2-unprivileged", &[]);
        append_tar_file_with_pax(
            &mut b,
            "bin/tool",
            0o755,
            b"tool-v2",
            &[(b"SCHILY.xattr.user.tool", &[0xde, 0xad, 0xbe, 0xef])],
        );
        append_tar_file_with_pax(&mut b, "bin/.wh.gone", 0o644, b"", &[]);
        b.finish().expect("finish layer2");
    }

    let oci_tar = build_oci_layout_tar(&[layer1, layer2]);
    let res = ingest_oci_tar(&store, oci_tar.as_slice(), &IngestOptions::default())
        .expect("ingest multi-layer OCI tar");
    let reader = ImageReader::load(&store, &res.image_id).expect("load");

    // /bin/ping replaced without xattrs -> capability cleared.
    let ping_ino = reader.resolve_path("/bin/ping").unwrap().unwrap();
    assert_eq!(
        reader.read_file(&store, ping_ino).unwrap(),
        b"ping-v2-unprivileged"
    );
    assert_eq!(
        reader
            .get_xattr(ping_ino, XATTR_SECURITY_CAPABILITY)
            .unwrap(),
        None
    );
    assert!(reader.xattrs(ping_ino).unwrap().is_empty());

    // /bin/tool has new xattr preserved.
    let tool_ino = reader.resolve_path("/bin/tool").unwrap().unwrap();
    assert_eq!(
        reader.get_xattr(tool_ino, b"user.tool").unwrap(),
        Some([0xde, 0xad, 0xbe, 0xef].as_slice())
    );

    // /bin/keep untouched -> retains lower-layer xattr.
    let keep_ino = reader.resolve_path("/bin/keep").unwrap().unwrap();
    assert_eq!(
        reader.get_xattr(keep_ino, b"user.keep").unwrap(),
        Some(b"stay".as_slice())
    );

    // /bin/gone removed by whiteout.
    assert_eq!(reader.resolve_path("/bin/gone").unwrap(), None);
}

/// 4. Corrupt / out-of-bounds xattr rejection in `ImageIndex::validate`, `decode_payload`, and
///    PAX tar ingest.
#[test]
fn corrupt_and_out_of_bounds_xattrs_rejected() {
    // 4a. Duplicate xattr names.
    let mut dup = minimal_two_inode_index();
    dup.xattrs.insert(
        ImageInodeId(2),
        vec![
            ImageXattr::new(b"user.a", b"1"),
            ImageXattr::new(b"user.a", b"2"),
        ],
    );
    assert!(dup.validate().is_err());

    // 4b. Unsorted xattr names.
    let mut unsorted = minimal_two_inode_index();
    unsorted.xattrs.insert(
        ImageInodeId(2),
        vec![
            ImageXattr::new(b"user.b", b"1"),
            ImageXattr::new(b"user.a", b"2"),
        ],
    );
    assert!(unsorted.validate().is_err());

    // 4c. Embedded NUL byte in name.
    let mut nul_name = minimal_two_inode_index();
    nul_name
        .xattrs
        .insert(ImageInodeId(2), vec![ImageXattr::new(b"user.a\0b", b"1")]);
    assert!(nul_name.validate().is_err());

    // 4d. Empty xattr name.
    let mut empty_name = minimal_two_inode_index();
    empty_name
        .xattrs
        .insert(ImageInodeId(2), vec![ImageXattr::new(b"", b"1")]);
    assert!(empty_name.validate().is_err());

    // 4e. Oversized xattr name.
    let mut big_name = minimal_two_inode_index();
    big_name.xattrs.insert(
        ImageInodeId(2),
        vec![ImageXattr::new(vec![b'x'; MAX_XATTR_NAME_LEN + 1], b"1")],
    );
    assert!(big_name.validate().is_err());

    // 4f. Oversized xattr value.
    let mut big_val = minimal_two_inode_index();
    big_val.xattrs.insert(
        ImageInodeId(2),
        vec![ImageXattr::new(
            b"user.big",
            vec![0u8; MAX_XATTR_VALUE_LEN + 1],
        )],
    );
    assert!(big_val.validate().is_err());

    // 4g. Exceeding MAX_XATTRS_PER_INODE.
    let mut too_many = minimal_two_inode_index();
    let list: Vec<ImageXattr> = (0..=MAX_XATTRS_PER_INODE)
        .map(|i| ImageXattr::new(format!("user.k{i:03}").into_bytes(), b"v"))
        .collect();
    too_many.xattrs.insert(ImageInodeId(2), list);
    assert!(too_many.validate().is_err());

    // 4h. Exceeding MAX_TOTAL_XATTR_BYTES_PER_IMAGE across inodes.
    // 65 attributes * 64 KiB each = 4,259,840 bytes > 4 MiB (split across 2 inodes: 33 + 32).
    let mut too_big_total = minimal_two_inode_index();
    let chunk = vec![0xaa; MAX_XATTR_VALUE_LEN];
    let list1: Vec<ImageXattr> = (0..33)
        .map(|i| ImageXattr::new(format!("user.a{i:02}").into_bytes(), chunk.clone()))
        .collect();
    let list2: Vec<ImageXattr> = (0..32)
        .map(|i| ImageXattr::new(format!("user.b{i:02}").into_bytes(), chunk.clone()))
        .collect();
    too_big_total.xattrs.insert(ImageInodeId(1), list1);
    too_big_total.xattrs.insert(ImageInodeId(2), list2);
    const {
        assert!(
            33 * MAX_XATTR_VALUE_LEN + 32 * MAX_XATTR_VALUE_LEN > MAX_TOTAL_XATTR_BYTES_PER_IMAGE
        );
    }
    assert!(too_big_total.validate().is_err());

    // 4i. Out-of-bounds inode ID in xattrs map.
    let mut oob_ino = minimal_two_inode_index();
    oob_ino
        .xattrs
        .insert(ImageInodeId(99), vec![ImageXattr::new(b"user.a", b"1")]);
    assert!(oob_ino.validate().is_err());

    // 4j. Wire-level v2 corruption: truncated xattrs, trailing byte, zero inode_xattr_count.
    let mut valid_v2 = minimal_two_inode_index();
    valid_v2
        .xattrs
        .insert(ImageInodeId(2), vec![ImageXattr::new(b"user.a", b"val")]);
    let v2_bytes = valid_v2.encode_payload().expect("encode v2");
    assert!(ImageIndex::decode_payload(Vec::new(), &v2_bytes).is_ok());

    let truncated = &v2_bytes[..v2_bytes.len() - 1];
    assert!(ImageIndex::decode_payload(Vec::new(), truncated).is_err());

    let mut trailing = v2_bytes.clone();
    trailing.push(0x00);
    assert!(ImageIndex::decode_payload(Vec::new(), &trailing).is_err());

    // v2 header with missing xattrs section bytes fails closed.
    let v2_empty = minimal_two_inode_index().encode_payload().unwrap();
    let missing_xattrs = &v2_empty[..v2_empty.len() - 4];
    assert!(ImageIndex::decode_payload(Vec::new(), missing_xattrs).is_err());

    // v2 header with inode_xattr_count == 0 and trailing garbage fails closed.
    let mut v2_zero_trailing = v2_empty;
    v2_zero_trailing.push(0x00);
    assert!(ImageIndex::decode_payload(Vec::new(), &v2_zero_trailing).is_err());

    // 4k. PAX tar ingest rejects empty xattr name and oversized xattr value.
    let tmp = TempDir::new("pax-reject");
    let store = LocalDirStore::open(&tmp.path).expect("open store");
    let mut bad_tar = Vec::new();
    {
        let mut b = tar::Builder::new(&mut bad_tar);
        append_tar_file_with_pax(&mut b, "bin/bad", 0o755, b"x", &[(b"SCHILY.xattr.", b"v")]);
        b.finish().expect("finish bad tar");
    }
    assert!(
        ingest_rootfs_tar(
            &store,
            bad_tar.as_slice(),
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .is_err()
    );
}

/// 5. `ingest_gpu_userspace_layer` determinism & content addressing across input orders,
///    staged host directories with different mtimes, and device nodes.
#[test]
fn ingest_gpu_userspace_layer_determinism_and_content_addressing() {
    let tmp = TempDir::new("gpu-layer-det");
    let store = LocalDirStore::open(tmp.path.join("blobs")).expect("open store");

    let libcuda_bytes = b"\x7fELF-mock-libcuda-550.54.14".to_vec();
    let libnvml_bytes = b"\x7fELF-mock-libnvidia-ml-550.54.14".to_vec();
    let nvidia_smi_bytes = b"\x7fELF-mock-nvidia-smi-binary".to_vec();

    let cfg = GpuUserspaceLayerConfig::new("550.54.14")
        .with_device_node(GpuDeviceNodeSpec::nvidia_ctl())
        .with_device_node(GpuDeviceNodeSpec::nvidia_gpu(0));

    // Order A
    let entries_a = vec![
        GpuLayerEntry::file_bytes(
            "/usr/lib/x86_64-linux-gnu/libcuda.so.550.54.14",
            libcuda_bytes.clone(),
            0o644,
        ),
        GpuLayerEntry::symlink(
            "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
            b"libcuda.so.550.54.14",
        ),
        GpuLayerEntry::file_bytes(
            "/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.550.54.14",
            libnvml_bytes.clone(),
            0o644,
        ),
        GpuLayerEntry::file_bytes("/usr/bin/nvidia-smi", nvidia_smi_bytes.clone(), 0o755),
    ];

    // Order B (reversed entries + reversed device node order)
    let mut entries_b = entries_a.clone();
    entries_b.reverse();
    let cfg_b = GpuUserspaceLayerConfig::new("550.54.14")
        .with_device_node(GpuDeviceNodeSpec::nvidia_gpu(0))
        .with_device_node(GpuDeviceNodeSpec::nvidia_ctl());

    let res_a = ingest_gpu_userspace_layer(&store, &entries_a, &cfg).expect("ingest order A");
    let res_b = ingest_gpu_userspace_layer(&store, &entries_b, &cfg_b).expect("ingest order B");
    assert_eq!(
        res_a.image_id, res_b.image_id,
        "different input orders must yield identical BlobId"
    );

    // Stage two separate host directories with different file mtimes and ingest via `_from_dir`.
    let stage1 = tmp.path.join("stage1");
    let stage2 = tmp.path.join("stage2");
    for (stage, mtime_offset_secs) in [(&stage1, 1_600_000_000u64), (&stage2, 1_750_000_000u64)] {
        let lib_dir = stage.join("usr/lib/x86_64-linux-gnu");
        let bin_dir = stage.join("usr/bin");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let libcuda_path = lib_dir.join("libcuda.so.550.54.14");
        let libnvml_path = lib_dir.join("libnvidia-ml.so.550.54.14");
        let smi_path = bin_dir.join("nvidia-smi");

        fs::write(&libcuda_path, &libcuda_bytes).unwrap();
        fs::write(&libnvml_path, &libnvml_bytes).unwrap();
        fs::write(&smi_path, &nvidia_smi_bytes).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(&libcuda_path, fs::Permissions::from_mode(0o644)).unwrap();
            fs::set_permissions(&libnvml_path, fs::Permissions::from_mode(0o644)).unwrap();
            fs::set_permissions(&smi_path, fs::Permissions::from_mode(0o755)).unwrap();
            symlink("libcuda.so.550.54.14", lib_dir.join("libcuda.so.1")).unwrap();
        }

        let ts = SystemTime::UNIX_EPOCH + Duration::from_secs(mtime_offset_secs);
        for p in [&libcuda_path, &libnvml_path, &smi_path] {
            let f = File::options().write(true).open(p).unwrap();
            f.set_modified(ts).unwrap();
        }
    }

    let res_dir1 =
        ingest_gpu_userspace_layer_from_dir(&store, &stage1, &cfg).expect("ingest stage1");
    let res_dir2 =
        ingest_gpu_userspace_layer_from_dir(&store, &stage2, &cfg).expect("ingest stage2");
    assert_eq!(
        res_dir1.image_id, res_dir2.image_id,
        "different host mtimes must yield identical BlobId"
    );
    assert_eq!(
        res_dir1.image_id, res_a.image_id,
        "staged directory ingest must match in-memory entry ingest BlobId"
    );

    // Verify ImageReader reads back every file, symlink, mode, normalized metadata, and CharDev.
    let reader = ImageReader::load(&store, &res_a.image_id).expect("load gpu layer");

    let cuda_ino = reader
        .resolve_path("/usr/lib/x86_64-linux-gnu/libcuda.so.550.54.14")
        .unwrap()
        .unwrap();
    let cuda_attr = reader.getattr(cuda_ino).unwrap();
    assert_eq!(cuda_attr.kind, InodeKind::Regular);
    assert_eq!(cuda_attr.mode, 0o644);
    assert_eq!(cuda_attr.uid, 0);
    assert_eq!(cuda_attr.gid, 0);
    assert_eq!(cuda_attr.mtime_sec, 0);
    assert_eq!(cuda_attr.mtime_nsec, 0);
    assert_eq!(reader.read_file(&store, cuda_ino).unwrap(), libcuda_bytes);

    let sym_ino = reader
        .resolve_path("/usr/lib/x86_64-linux-gnu/libcuda.so.1")
        .unwrap()
        .unwrap();
    assert_eq!(reader.getattr(sym_ino).unwrap().kind, InodeKind::Symlink);
    assert_eq!(reader.readlink(sym_ino).unwrap(), b"libcuda.so.550.54.14");
    assert_eq!(
        reader
            .resolve_path_follow("/usr/lib/x86_64-linux-gnu/libcuda.so.1", true)
            .unwrap(),
        Some(cuda_ino)
    );

    let smi_ino = reader.resolve_path("/usr/bin/nvidia-smi").unwrap().unwrap();
    assert_eq!(reader.getattr(smi_ino).unwrap().mode, 0o755);
    assert_eq!(reader.read_file(&store, smi_ino).unwrap(), nvidia_smi_bytes);

    let ctl_ino = reader.resolve_path("/dev/nvidiactl").unwrap().unwrap();
    let ctl_attr = reader.getattr(ctl_ino).unwrap();
    assert_eq!(ctl_attr.kind, InodeKind::CharDevice);
    assert_eq!(ctl_attr.mode, 0o666);
    assert_eq!(ctl_attr.rdev_major, 195);
    assert_eq!(ctl_attr.rdev_minor, 255);
    assert_eq!(ctl_attr.linux_rdev(), encode_linux_rdev(195, 255));

    let gpu0_ino = reader.resolve_path("/dev/nvidia0").unwrap().unwrap();
    let gpu0_attr = reader.getattr(gpu0_ino).unwrap();
    assert_eq!(gpu0_attr.kind, InodeKind::CharDevice);
    assert_eq!(gpu0_attr.mode, 0o666);
    assert_eq!(gpu0_attr.rdev_major, 195);
    assert_eq!(gpu0_attr.rdev_minor, 0);
    assert_eq!(gpu0_attr.linux_rdev(), encode_linux_rdev(195, 0));
}

/// 6. Security & validation in `ingest_gpu_userspace_layer`.
#[test]
fn ingest_gpu_userspace_layer_rejects_invalid_inputs_and_budget_overflow() {
    let tmp = TempDir::new("gpu-layer-sec");
    let store = LocalDirStore::open(tmp.path.join("blobs")).expect("open store");
    let cfg = GpuUserspaceLayerConfig::new("550.54.14");

    // Empty driver version rejected.
    let empty_ver = GpuUserspaceLayerConfig::new("");
    assert!(ingest_gpu_userspace_layer(&store, &[], &empty_ver).is_err());

    // Path traversal (`..`) in entry path rejected.
    let traversal = vec![GpuLayerEntry::file_bytes(
        "/usr/lib/../../etc/passwd",
        b"nope",
        0o644,
    )];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &traversal, &cfg),
        Err(ImageError::InvalidPath(_))
    ));

    // Escaping symlink target rejected.
    let escaping_sym = vec![GpuLayerEntry::symlink(
        "/usr/lib/libcuda.so.1",
        b"../../../../etc/shadow",
    )];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &escaping_sym, &cfg),
        Err(ImageError::InvalidPath(_))
    ));

    // Duplicate guest paths rejected.
    let dup = vec![
        GpuLayerEntry::file_bytes("/usr/bin/nvidia-smi", b"a", 0o755),
        GpuLayerEntry::file_bytes("/usr/bin/nvidia-smi", b"b", 0o755),
    ];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &dup, &cfg),
        Err(ImageError::InvalidPath(_))
    ));

    // Conflicting ancestor/descendant paths rejected.
    let conflict = vec![
        GpuLayerEntry::file_bytes("/usr/bin/nvidia-smi", b"a", 0o755),
        GpuLayerEntry::file_bytes("/usr/bin/nvidia-smi/child", b"b", 0o644),
    ];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &conflict, &cfg),
        Err(ImageError::InvalidPath(_))
    ));

    // Entry colliding with a configured device node rejected.
    let cfg_with_dev =
        GpuUserspaceLayerConfig::new("550.54.14").with_device_node(GpuDeviceNodeSpec::nvidia_ctl());
    let dev_collision = vec![GpuLayerEntry::file_bytes("/dev/nvidiactl", b"fake", 0o644)];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &dev_collision, &cfg_with_dev),
        Err(ImageError::InvalidPath(_))
    ));

    // IngestBudget overflow (max_layer_uncompressed_bytes) rejected.
    let tight_cfg = GpuUserspaceLayerConfig::new("550.54.14")
        .with_ingest_options(IngestOptions::default().with_max_layer_uncompressed_bytes(16));
    let oversized = vec![GpuLayerEntry::file_bytes(
        "/usr/lib/x86_64-linux-gnu/libcuda.so.550.54.14",
        vec![0u8; 32],
        0o644,
    )];
    assert!(matches!(
        ingest_gpu_userspace_layer(&store, &oversized, &tight_cfg),
        Err(ImageError::InvalidArchive(_))
    ));

    // Staged directory with escaping symlink rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let bad_stage = tmp.path.join("bad-stage");
        fs::create_dir_all(bad_stage.join("usr/lib")).unwrap();
        symlink(
            "../../../../etc/passwd",
            bad_stage.join("usr/lib/escape.so"),
        )
        .unwrap();
        assert!(matches!(
            ingest_gpu_userspace_layer_from_dir(&store, &bad_stage, &cfg),
            Err(ImageError::InvalidPath(_))
        ));
    }
}

/// 7. `ingest_gpu_userspace_layer_from_dir` enforces `max_layer_entries` across all entry kinds
///    (directories, regular files, and symlinks) during the host walk.
#[test]
fn ingest_gpu_userspace_layer_from_dir_enforces_max_layer_entries_on_files_and_symlinks() {
    let tmp = TempDir::new("gpu-layer-entry-cap");
    let store = LocalDirStore::open(tmp.path.join("blobs")).expect("open store");
    let stage = tmp.path.join("stage");
    fs::create_dir_all(&stage).unwrap();

    // Create 3 regular files + 1 symlink directly in the staged root (0 subdirectories).
    fs::write(stage.join("a.so"), b"a").unwrap();
    fs::write(stage.join("b.so"), b"b").unwrap();
    fs::write(stage.join("c.so"), b"c").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("a.so", stage.join("d.so")).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::write(stage.join("d.so"), b"d").unwrap();
    }

    // Cap of 3 entries must reject the 4-entry directory during the host walk.
    let tight_cfg = GpuUserspaceLayerConfig::new("550.54.14")
        .with_ingest_options(IngestOptions::default().with_max_layer_entries(3));
    let err = ingest_gpu_userspace_layer_from_dir(&store, &stage, &tight_cfg).unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidArchive(_)),
        "expected InvalidArchive when max_layer_entries exceeded, got {err:?}"
    );
    assert!(
        err.to_string().contains("staged gpu layer directory"),
        "entry limit should trip during host walk, got: {err}"
    );

    // Cap of 4 entries succeeds for the 4 entries.
    let ok_cfg = GpuUserspaceLayerConfig::new("550.54.14")
        .with_ingest_options(IngestOptions::default().with_max_layer_entries(4));
    ingest_gpu_userspace_layer_from_dir(&store, &stage, &ok_cfg)
        .expect("4 entries within max_layer_entries=4 should succeed");
}

/// 8. `ingest_gpu_userspace_layer_from_dir` rejects non-UTF-8 filenames instead of mangling them.
#[cfg(unix)]
#[test]
fn ingest_gpu_userspace_layer_from_dir_rejects_non_utf8_filenames() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new("gpu-layer-non-utf8");
    let store = LocalDirStore::open(tmp.path.join("blobs")).expect("open store");
    let cfg = GpuUserspaceLayerConfig::new("550.54.14");

    // Non-UTF-8 regular file name.
    let stage_file = tmp.path.join("stage-file");
    fs::create_dir_all(&stage_file).unwrap();
    let bad_name = OsStr::from_bytes(b"libcuda-\xff\xfe.so");
    fs::write(stage_file.join(bad_name), b"bytes").unwrap();
    let err = ingest_gpu_userspace_layer_from_dir(&store, &stage_file, &cfg).unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidPath(_)),
        "expected InvalidPath for non-UTF-8 filename, got {err:?}"
    );

    // Non-UTF-8 directory name.
    let stage_dir = tmp.path.join("stage-dir");
    fs::create_dir_all(stage_dir.join(OsStr::from_bytes(b"dir-\x80"))).unwrap();
    let err = ingest_gpu_userspace_layer_from_dir(&store, &stage_dir, &cfg).unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidPath(_)),
        "expected InvalidPath for non-UTF-8 directory name, got {err:?}"
    );
}
