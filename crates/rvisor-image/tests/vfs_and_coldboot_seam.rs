#![forbid(unsafe_code)]

//! Cross-crate seam tests for:
//! - Seam 1a (`rvisor-image::ImageReader` <-> `rvisor-kernel-fs::FsBacking` metadata + `&dyn BlobStore`)
//! - Seam 1b (`rvisor-worker-pager::PagerClient::resolve_blob` faulting image file extents)
//! - Seam 1c (`rvisor-blob::ColdBootSpec` loading both raw ELF `Data` and `RVIM` `ImageIndex`)

use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobClass, BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_image::{
    ImageConfig, ImageDirent, ImageIndex, ImageInode, ImageInodeId, ImageReader, IngestOptions,
    InodeKind, ROOT_INODE_ID, ingest_single_binary,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{PagerClient, PagerConfig, PagerDaemon, SandboxRegistration};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-seam-{label}-{}-{n}",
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

#[test]
fn dyn_blob_store_cold_boot_image_reader_and_pager_extent_faulting() {
    let tmp = TempDir::new("dyn-pager");
    let local_store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let dyn_store: Arc<dyn BlobStore> = local_store.clone();
    let dyn_ref: &dyn BlobStore = dyn_store.as_ref();

    // Synthesize a 300 KiB payload (larger than one 256 KiB pager fetch unit) representing
    // a guest ELF binary inside an RVIM rootfs image.
    let mut elf_bytes = vec![0u8; 300 * 1024];
    elf_bytes[0..4].copy_from_slice(b"\x7fELF");
    for (i, b) in elf_bytes[4..].iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8;
    }

    // 1. Ingest through `&dyn BlobStore` AND verify `Arc<dyn BlobStore>` also implements BlobStore.
    let cfg = ImageConfig {
        entrypoint: vec!["/bin/guest".into()],
        cmd: vec!["--hello".into()],
        env: vec!["HOME=/root".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let ingested = ingest_single_binary(
        dyn_ref,
        "/bin/guest",
        &elf_bytes,
        cfg.clone(),
        &IngestOptions::default(),
    )
    .unwrap();
    assert_eq!(ingested.image_id.tag.class(), BlobClass::Index);

    // 2. Wrap into a ColdBootSpec (Seam 1c) and round-trip through `&dyn BlobStore`.
    let spec = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["/bin/guest".into(), "--arg".into()],
        env: vec!["FOO=bar".into()],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = dyn_store.put_cold_boot_spec(&spec).unwrap();
    let loaded_spec = dyn_ref.get_cold_boot_spec(&spec_id).unwrap();
    assert_eq!(loaded_spec, spec);

    // Also verify G1 raw-ELF ColdBootSpec (`BlobClass::Data` in spec.image) round-trips cleanly.
    let (raw_elf_id, _) = dyn_ref.put_data(&elf_bytes[..4096]).unwrap();
    let raw_spec = ColdBootSpec {
        image: raw_elf_id,
        argv: vec!["/init".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (raw_spec_id, _) = dyn_ref.put_cold_boot_spec(&raw_spec).unwrap();
    assert_eq!(
        dyn_ref
            .get_cold_boot_spec(&raw_spec_id)
            .unwrap()
            .image
            .tag
            .class(),
        BlobClass::Data
    );

    // 3. Load ImageReader via `&dyn BlobStore` and verify every FsBacking / BackingEntry field.
    let reader = ImageReader::load(dyn_ref, &loaded_spec.image).unwrap();
    assert_eq!(reader.config(), &cfg);

    let root = reader.getattr(ROOT_INODE_ID).unwrap();
    assert_eq!(root.kind, InodeKind::Directory);
    assert_eq!(root.full_mode(), 0o040_755);
    assert_eq!(root.linux_rdev(), 0);

    let bin_ino = reader
        .lookup(ROOT_INODE_ID, b"bin")
        .unwrap()
        .expect("/bin exists");
    let guest_ino = reader
        .lookup(bin_ino, b"guest")
        .unwrap()
        .expect("/bin/guest exists");
    let guest_attr = reader.getattr(guest_ino).unwrap();
    assert_eq!(guest_attr.kind, InodeKind::Regular);
    assert_eq!(guest_attr.full_mode(), 0o100_755);
    assert_eq!(guest_attr.size, elf_bytes.len() as u64);

    // Verify sparse/range reads through `&dyn BlobStore`.
    let direct_slice = reader
        .read_file_range(dyn_ref, guest_ino, 250 * 1024, 16 * 1024)
        .unwrap();
    assert_eq!(direct_slice, &elf_bytes[250 * 1024..266 * 1024]);

    // 4. Fault the image file's extents through PagerDaemon + PagerClient (Seam 1b), verifying
    //    the returned host File descriptor delivers exact page-aligned bytes across fetch units.
    let pager_sock = tmp.path().join("pager.sock");
    let mut pager_cfg = PagerConfig::new(tmp.path().join("cache"));
    pager_cfg.fetch_unit_bytes = 256 * 1024;
    let daemon = PagerDaemon::new(pager_cfg, local_store).unwrap();
    let job_id = JobId::new(1, 77);
    daemon
        .register_sandbox(SandboxRegistration::new(job_id, 1, PlacementEpoch(1)))
        .unwrap();
    daemon.bind_unix(&pager_sock).unwrap();

    let mut client = PagerClient::connect_unix(job_id, &pager_sock).unwrap();
    let extents = reader.file_extents(guest_ino).unwrap();
    assert!(!extents.is_empty());

    let mut reconstructed = vec![0u8; guest_attr.size as usize];
    for ext in extents {
        // Resolve the tail page across the 256 KiB fetch-unit boundary in two calls to confirm
        // sparse host-file offsets match `ext.blob_offset`.
        let mut cursor = 0u64;
        while cursor < u64::from(ext.len) {
            let blob_off = u64::from(ext.blob_offset) + cursor;
            let want = (u64::from(ext.len) - cursor).min(64 * 1024);
            let resolved = client.resolve_blob(ext.blob_id, blob_off, want).unwrap();
            assert!(resolved.present_offset <= blob_off);
            assert!(resolved.present_offset + resolved.present_len >= blob_off + want);

            let mut buf = vec![0u8; want as usize];
            resolved.file.read_exact_at(&mut buf, blob_off).unwrap();
            let file_pos = (ext.file_offset + cursor) as usize;
            reconstructed[file_pos..file_pos + want as usize].copy_from_slice(&buf);
            cursor += want;
        }
    }
    assert_eq!(reconstructed, elf_bytes);
    daemon.shutdown();
}

#[test]
fn linux_rdev_encoding_matches_glibc_makedev() {
    let dev_null = ImageInode {
        id: ImageInodeId(2),
        kind: InodeKind::CharDevice,
        mode: 0o666,
        uid: 0,
        gid: 0,
        size: 0,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink: 1,
        rdev_major: 1,
        rdev_minor: 3,
        data_start: 0,
        data_len: 0,
    };
    assert_eq!(dev_null.full_mode(), 0o020_666);
    assert_eq!(dev_null.linux_rdev(), (1 << 8) | 3);

    // High major/minor bits (>12-bit major, >8-bit minor) must occupy disjoint Linux bitfields.
    let ext_dev = ImageInode {
        rdev_major: 0x12345,
        rdev_minor: 0x6789a,
        ..dev_null
    };
    let rdev = ext_dev.linux_rdev();
    let decoded_major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & 0xffff_f000);
    let decoded_minor = (rdev & 0xff) | ((rdev >> 12) & 0xffff_ff00);
    assert_eq!(decoded_major, 0x12345);
    assert_eq!(decoded_minor, 0x6789a);

    // Verify minimal ImageIndex with a device node validates and round-trips.
    let idx = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![],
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
            dev_null,
        ],
        dirents: vec![ImageDirent {
            name_offset: 0,
            name_len: 4,
            child: ImageInodeId(2),
            kind: InodeKind::CharDevice,
        }],
        extents: vec![],
        string_pool: b"null".to_vec(),
        xattrs: Default::default(),
    };
    idx.validate().unwrap();
}
