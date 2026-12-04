#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, LeafManifest,
    LocalDirStore, MemoryStore, hash_data,
};
use rvisor_image::context_upload::layout::{ContextLayout, LayoutReceiver};
use rvisor_image::context_upload::{
    CommitResult, ContextEntry, ContextEntryKind, ContextUploadError, ContextUploadOptions,
    listing, missing, put_files,
};
use rvisor_image::{ContextReceiver, ImageReader, commit_context};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    PagerBlobStore, PagerClient, PagerClientBlobStore, PagerConfig, PagerDaemon,
    SandboxRegistration,
};

const LAYOUTS: [ContextLayout; 5] = [
    ContextLayout::Packed,
    ContextLayout::Direct,
    ContextLayout::Directory,
    ContextLayout::DigestPrefix,
    ContextLayout::HybridDirectory,
];

#[derive(Default)]
struct Store {
    inner: MemoryStore,
    data_reads: Mutex<Vec<BlobId>>,
}

impl BlobStore for Store {
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        if id.tag.class() == BlobClass::Data {
            self.data_reads.lock().unwrap().push(*id);
        }
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.data_reads.lock().unwrap().push(*id);
        self.inner.get_range(id, offset, len)
    }
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
    fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, version)
    }
}

fn file(path: &str, bytes: &[u8]) -> ContextEntry {
    ContextEntry {
        path: path.to_owned(),
        mode: 0o644,
        mtime: -10,
        kind: ContextEntryKind::File {
            size: bytes.len() as u64,
            digest: hash_data(bytes).digest,
        },
    }
}

fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut data = (bytes.len() as u32).to_le_bytes().to_vec();
    data.extend(bytes);
    data
}

fn committed(result: CommitResult) -> (BlobId, u64) {
    let CommitResult::Committed {
        context_id,
        store_put_bytes,
        ..
    } = result
    else {
        panic!("expected committed image")
    };
    (context_id, store_put_bytes)
}

#[test]
fn public_commits_match_hybrid_across_manifest_and_upload_orders() {
    let large = vec![0x5a; 8193];
    let files = [
        ("d/a", b"abc".as_slice()),
        ("d/b", b"xyz"),
        ("e/c", b"123"),
        ("big", large.as_slice()),
    ];
    let opts = ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default()
            .with_blob_cap(4096)
            .with_small_file_threshold(512),
        ..Default::default()
    };

    let mut expected = None;
    for reverse_upload in [false, true] {
        for reverse_manifest in [false, true] {
            let receiver = ContextReceiver::new(Store::default(), opts.clone());
            let store = receiver.store();
            let mut uploads = files;
            if reverse_upload {
                uploads.reverse();
            }
            for (_, data) in uploads {
                put_files(store, frame(data).as_slice(), &opts).unwrap();
            }
            let mut entries = files.map(|(path, data)| file(path, data));
            if reverse_manifest {
                entries.reverse();
            }
            let id = committed(commit_context(store, &entries, &opts).unwrap()).0;
            let mut hybrid = LayoutReceiver::new(store, &opts, ContextLayout::HybridDirectory);
            assert_eq!(committed(hybrid.commit(&entries).unwrap()).0, id);
            assert_eq!(committed(receiver.commit(&entries).unwrap()).0, id);
            assert_eq!(*expected.get_or_insert(id), id);

            let reader = ImageReader::load(store, &id).unwrap();
            assert!(reader.refs().contains(&hash_data(&large)));
            for chunk in large.chunks(4096) {
                assert!(!reader.refs().contains(&hash_data(chunk)));
            }
        }
    }
}

#[test]
fn public_receiver_reuses_manifest_and_rebuilds_collected_blobs() {
    let receiver = ContextReceiver::new(Store::default(), ContextUploadOptions::default());
    let store = receiver.store();
    let mut entries = [file("dir/a", b"abc"), file("dir/b", b"xyz")];
    for data in [b"abc", b"xyz"] {
        put_files(store, frame(data).as_slice(), receiver.options()).unwrap();
    }
    let (id, _) = committed(receiver.commit(&entries).unwrap());
    let pack = hash_data(b"abcxyz");
    assert_eq!(ImageReader::load(store, &id).unwrap().refs(), &[pack]);

    entries.reverse();
    store.data_reads.lock().unwrap().clear();
    assert_eq!(committed(receiver.commit(&entries).unwrap()), (id, 0));
    assert!(store.data_reads.lock().unwrap().is_empty());

    for lost in [id, pack] {
        let bytes = store.head(&lost).unwrap().unwrap().size;
        assert!(store.delete(&lost, None).unwrap());
        assert_eq!(committed(receiver.commit(&entries).unwrap()), (id, bytes));
        assert!(store.head(&lost).unwrap().is_some());
    }
}

#[test]
fn group_hits_match_stateless_commits_after_content_order_and_metadata_changes() {
    let opts = ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default().with_blob_cap(6),
        ..Default::default()
    };
    let receiver = ContextReceiver::new(Store::default(), opts.clone());
    let store = receiver.store();
    let plain = MemoryStore::new();
    let mut entries = [
        file("d/a", b"aa"),
        file("d/b", b"bb"),
        file("d/c", b"aa"),
        file("d/d", b"ccc"),
        file("d/e", b"dd"),
        file("z/a", b"ee"),
        file("z/b", b"ff"),
        file("large", b"direct!"),
        file("empty", b""),
    ];
    for bytes in [
        b"aa".as_slice(),
        b"bb",
        b"ccc",
        b"dd",
        b"ee",
        b"ff",
        b"BB",
        b"direct!",
        b"",
    ] {
        store.put_data(bytes).unwrap();
        plain.put_data(bytes).unwrap();
    }
    let blobs = |s: &MemoryStore| -> HashMap<_, _> {
        s.list(None)
            .unwrap()
            .into_iter()
            .map(|(id, _)| (id, s.get(&id).unwrap()))
            .collect()
    };
    let check = |entries: &[ContextEntry], expected_reads: &[&[u8]]| {
        store.data_reads.lock().unwrap().clear();
        let result = receiver.commit(entries).unwrap();
        let reference = commit_context(&plain, entries, &opts).unwrap();
        assert_eq!(result, reference);
        assert_eq!(
            *store.data_reads.lock().unwrap(),
            expected_reads
                .iter()
                .map(|b| hash_data(b))
                .collect::<Vec<_>>()
        );
        let id = committed(result).0;
        assert_eq!(
            listing(store, &id, &opts).unwrap(),
            listing(&plain, &id, &opts).unwrap()
        );
        assert_eq!(blobs(&store.inner), blobs(&plain));
    };

    check(&entries, &[b"aa", b"bb", b"ccc", b"dd", b"ee", b"ff"]);
    entries[1] = file("d/b", b"BB");
    check(&entries, &[b"aa", b"BB", b"ccc", b"dd"]);
    for entry in &mut entries {
        entry.mtime += 1;
    }
    check(&entries, &[]);
    entries[1].path = "d/b2".into();
    entries[5].path = "other/a".into();
    entries[6].path = "other/b".into();
    check(&entries, &[]);
    entries[1].path = "d/0".into();
    check(&entries, &[b"BB", b"aa", b"ccc", b"dd"]);
}

#[test]
fn group_hit_rebuilds_only_the_group_with_a_collected_pack() {
    let opts = ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default().with_blob_cap(4),
        ..Default::default()
    };
    let receiver = ContextReceiver::new(Store::default(), opts);
    let store = receiver.store();
    let mut entries = [
        file("d/a", b"aa"),
        file("d/b", b"bb"),
        file("d/c", b"cc"),
        file("d/d", b"dd"),
        file("e/a", b"ee"),
        file("e/b", b"ff"),
    ];
    for bytes in [b"aa", b"bb", b"cc", b"dd", b"ee", b"ff"] {
        store.put_data(bytes).unwrap();
    }
    committed(receiver.commit(&entries).unwrap());
    let lost = hash_data(b"ccdd");
    assert!(store.delete(&lost, None).unwrap());
    entries[0].mtime += 1;
    store.data_reads.lock().unwrap().clear();
    let (id, _) = committed(receiver.commit(&entries).unwrap());
    assert_eq!(
        *store.data_reads.lock().unwrap(),
        [b"aa", b"bb", b"cc", b"dd"].map(|b| hash_data(b))
    );
    assert_eq!(store.get(&lost).unwrap(), b"ccdd");
    assert!(
        ImageReader::load(store, &id)
            .unwrap()
            .refs()
            .contains(&lost)
    );
}

#[test]
fn round_trip_order_memo_and_collected_objects_in_each_layout() {
    let payload = vec![0x5a; 8193];
    let files: [(&str, &[u8]); 6] = [
        ("dir/a", b"abc"),
        ("dir/b", b"xyz"),
        ("other/duplicate", b"abc"),
        ("big", &payload),
        ("empty", b""),
        ("other/c", b"c"),
    ];
    let mut opts = ContextUploadOptions::default();
    opts.ingest = opts
        .ingest
        .with_blob_cap(4096)
        .with_small_file_threshold(512)
        .with_small_file_memory_budget(0);
    for layout in LAYOUTS {
        let mut first = None;
        for reverse in [false, true] {
            let store = Store::default();
            let mut receiver = LayoutReceiver::new(&store, &opts, layout);
            let mut ordered = files;
            if reverse {
                ordered.reverse();
                store.put_data(b"unrelated").unwrap();
            }
            let mut entries = Vec::new();
            for (path, data) in ordered {
                put_files(&store, frame(data).as_slice(), &opts).unwrap();
                entries.push(file(path, data));
            }
            entries.push(ContextEntry {
                path: "link".into(),
                mode: 0o777,
                mtime: 9,
                kind: ContextEntryKind::Symlink {
                    target: "dir/a".into(),
                },
            });
            let (id, written) = committed(receiver.commit(&entries).unwrap());
            assert!(written > 0);
            if let Some(previous) = first.replace(id) {
                assert_eq!(previous, id);
            }
            let reader = ImageReader::load(&store, &id).unwrap();
            for (path, data) in files {
                let ino = reader.resolve_path(path).unwrap().unwrap();
                assert_eq!(reader.read_file(&store, ino).unwrap(), data);
                assert_eq!(reader.getattr(ino).unwrap().mtime_sec, -10);
            }
            assert_eq!(
                reader
                    .readlink(reader.resolve_path("link").unwrap().unwrap())
                    .unwrap(),
                b"dir/a"
            );
            let extents = reader
                .file_extents(reader.resolve_path("big").unwrap().unwrap())
                .unwrap();
            if matches!(
                layout,
                ContextLayout::HybridDirectory | ContextLayout::Direct
            ) {
                assert_eq!(extents.len(), 1);
                assert_eq!(extents[0].blob_id, hash_data(&payload));
            } else {
                assert_eq!(extents.len(), 3);
            }
            entries.reverse();
            store.data_reads.lock().unwrap().clear();
            assert_eq!(committed(receiver.commit(&entries).unwrap()), (id, 0));
            assert_eq!(
                store.data_reads.lock().unwrap().is_empty(),
                layout != ContextLayout::Packed
            );

            if let Some(derived) = reader
                .refs()
                .iter()
                .find(|id| files.iter().all(|(_, b)| hash_data(b) != **id))
            {
                store.delete(derived, None).unwrap();
                assert_eq!(committed(receiver.commit(&entries).unwrap()).0, id);
                assert!(store.head(derived).unwrap().is_some());
            }
            store.delete(&id, None).unwrap();
            assert_eq!(committed(receiver.commit(&entries).unwrap()).0, id);
            store.delete(&hash_data(b"abc"), None).unwrap();
            assert_eq!(
                receiver.commit(&entries).unwrap(),
                CommitResult::Missing(vec![hash_data(b"abc").digest])
            );
        }
    }
}

#[test]
fn each_layout_enforces_entry_byte_inode_and_upload_limits() {
    let store = Store::default();
    let opts = ContextUploadOptions {
        max_entries: 2,
        max_file_bytes: 2,
        max_put_files_total_bytes: 3,
        max_put_files_count: 2,
        max_missing_digests: 1,
        ..Default::default()
    };
    let a = file("dir/a", b"ab");
    let b = file("dir/b", b"ab");
    for layout in LAYOUTS {
        assert!(matches!(
            missing(&store, &[[0; 32]; 2], &opts),
            Err(ContextUploadError::LimitExceeded(_))
        ));
        for request in [
            frame(b"abc"),
            [frame(b"ab"), frame(b"ab")].concat(),
            [frame(b""), frame(b""), frame(b"")].concat(),
        ] {
            assert!(matches!(
                put_files(&store, request.as_slice(), &opts),
                Err(ContextUploadError::LimitExceeded(_))
            ));
        }
        put_files(&store, frame(b"ab").as_slice(), &opts).unwrap();
        let mut receiver = LayoutReceiver::new(&store, &opts, layout);
        assert!(matches!(
            receiver.commit(&[a.clone(), b.clone(), file("c", b"")]),
            Err(ContextUploadError::LimitExceeded(_))
        ));
        let valid = [a.clone(), b.clone()];
        committed(receiver.commit(&valid).unwrap());
        for ingest in [
            opts.ingest.clone().with_max_layer_entries(1),
            opts.ingest.clone().with_max_total_inodes(3),
            opts.ingest.clone().with_max_layer_uncompressed_bytes(3),
            opts.ingest.clone().with_max_total_uncompressed_bytes(3),
        ] {
            let limited = ContextUploadOptions {
                ingest,
                ..opts.clone()
            };
            assert!(matches!(
                LayoutReceiver::new(&store, &limited, layout).commit(&valid),
                Err(ContextUploadError::LimitExceeded(_))
            ));
        }
    }
}

#[test]
fn stable_groups_share_a_pack_and_leave_other_groups_intact_after_an_edit() {
    // Choose different byte strings in the same first-byte bucket, and a third outside it.
    let a = b"seed".as_slice();
    let prefix = hash_data(a).digest[0];
    let same = (0u32..)
        .map(u32::to_le_bytes)
        .find(|bytes| hash_data(bytes).digest[0] == prefix)
        .unwrap();
    let edited_prefix = hash_data(b"edited").digest[0];
    let other = (0u32..)
        .map(u32::to_le_bytes)
        .find(|bytes| ![prefix, edited_prefix].contains(&hash_data(bytes).digest[0]))
        .unwrap();
    for layout in [
        ContextLayout::Directory,
        ContextLayout::DigestPrefix,
        ContextLayout::HybridDirectory,
    ] {
        let opts = ContextUploadOptions::default();
        let store = MemoryStore::new();
        let mut receiver = LayoutReceiver::new(&store, &opts, layout);
        let mut entries = [file("d1/a", a), file("d1/b", &same), file("d2/c", &other)];
        for bytes in [a, &same, &other, b"edited"] {
            put_files(&store, frame(bytes).as_slice(), &opts).unwrap();
        }
        let blobs = |id| {
            let reader = ImageReader::load(&store, &id).unwrap();
            ["d1/a", "d1/b", "d2/c"].map(|name| {
                let ino = reader.resolve_path(name).unwrap().unwrap();
                reader.file_extents(ino).unwrap()[0].blob_id
            })
        };
        let before = blobs(committed(receiver.commit(&entries).unwrap()).0);
        assert_eq!(before[0], before[1]);
        assert_ne!(before[0], before[2]);
        entries[0] = file("d1/a", b"edited");
        let after = blobs(committed(receiver.commit(&entries).unwrap()).0);
        assert_eq!(before[2], after[2]);
        assert_ne!(before[0], after[0]);
    }
}

const FLOOR_FILES: [(&str, &[u8]); 7] = [
    ("a/deep/leaf", b"aa"),
    ("a/own", b"bbbb"),
    ("b/child/leaf", b"c"),
    ("b/empty", b""),
    ("b/large", b"directly stored"),
    ("root", b"dd"),
    ("z/leaf", b"eeeeee"),
];

fn floor_fixture(store: &Store) -> [ContextEntry; FLOOR_FILES.len()] {
    FLOOR_FILES.map(|(path, data)| {
        store.put_data(data).unwrap();
        file(path, data)
    })
}

fn floor_options(cap: usize) -> ContextUploadOptions {
    ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default()
            .with_blob_cap(cap)
            .with_small_file_threshold(6),
        ..Default::default()
    }
}

#[test]
fn floor_zero_matches_the_directory_image() {
    let opts = floor_options(12);
    let store = Store::default();
    let entries = floor_fixture(&store);
    let mut hybrid = LayoutReceiver::new(&store, &opts, ContextLayout::HybridDirectory);
    let id = committed(hybrid.commit(&entries).unwrap()).0;
    // The content-addressed index on main at f1b07ff34 for this fixture.
    assert_eq!(
        id.digest,
        [
            32, 130, 174, 24, 91, 32, 103, 247, 24, 96, 60, 106, 194, 163, 244, 116, 30, 208, 62,
            2, 191, 212, 83, 211, 1, 39, 203, 133, 22, 205, 175, 85
        ]
    );
    let mut floor = LayoutReceiver::new(&store, &opts, ContextLayout::HybridFloor { floor: 0 });
    assert_eq!(committed(floor.commit(&entries).unwrap()), (id, 0));
}

#[test]
fn high_floor_packs_all_small_files_in_path_order_up_to_the_blob_cap() {
    for (cap, packs) in [
        (32, vec![b"aabbbbcddeeeeee".as_slice()]),
        (12, vec![b"aabbbbcdd".as_slice(), b"eeeeee"]),
    ] {
        let opts = floor_options(cap);
        let store = Store::default();
        let mut entries = floor_fixture(&store);
        entries.reverse();
        let mut receiver =
            LayoutReceiver::new(&store, &opts, ContextLayout::HybridFloor { floor: 100 });
        let id = committed(receiver.commit(&entries).unwrap()).0;
        let reader = ImageReader::load(&store, &id).unwrap();
        assert_eq!(reader.refs().len(), packs.len() + 1);
        for bytes in packs.into_iter().chain([b"directly stored".as_slice()]) {
            assert!(reader.refs().contains(&hash_data(bytes)));
        }
        for (path, bytes) in FLOOR_FILES {
            let ino = reader.resolve_path(path).unwrap().unwrap();
            assert_eq!(reader.read_file(&store, ino).unwrap(), bytes);
        }
    }
}

#[test]
fn floor_keeps_complete_subtrees_and_rereads_only_the_edited_group() {
    let opts = floor_options(12);
    let store = Store::default();
    let mut entries = floor_fixture(&store);
    let mut receiver = LayoutReceiver::new(&store, &opts, ContextLayout::HybridFloor { floor: 6 });
    let id = committed(receiver.commit(&entries).unwrap()).0;
    let reader = ImageReader::load(&store, &id).unwrap();
    // a reaches the floor with its child, z reaches it alone, and b/child joins the root.
    let packs = [b"aabbbb".as_slice(), b"eeeeee", b"cdd", b"directly stored"];
    assert_eq!(reader.refs().len(), packs.len());
    for bytes in packs {
        assert!(reader.refs().contains(&hash_data(bytes)));
    }
    entries[2] = file("b/child/leaf", b"C");
    store.put_data(b"C").unwrap();
    store.data_reads.lock().unwrap().clear();
    let edited = committed(receiver.commit(&entries).unwrap()).0;
    assert_eq!(
        *store.data_reads.lock().unwrap(),
        [hash_data(b"C"), hash_data(b"dd")]
    );
    let reader = ImageReader::load(&store, &edited).unwrap();
    assert!(reader.refs().contains(&hash_data(b"Cdd")));
    for bytes in [b"aabbbb".as_slice(), b"eeeeee"] {
        assert!(reader.refs().contains(&hash_data(bytes)));
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rv-ctx-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PagerTrackingStore {
    inner: LocalDirStore,
    data_gets: AtomicU64,
    sidecar_hits: AtomicU64,
}

impl BlobStore for PagerTrackingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        if id.tag.class() == BlobClass::Data {
            self.data_gets.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.inner.store_leaf_manifest(id, manifest)
    }
}

impl PagerBlobStore for PagerTrackingStore {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        let manifest = self.inner.get_leaf_manifest_sidecar(id)?;
        if manifest.is_some() {
            self.sidecar_hits.fetch_add(1, Ordering::Relaxed);
        }
        Ok(manifest)
    }
}

#[test]
fn put_files_writes_sidecar_only_above_blob_cap() {
    let dir = TempDir::new("sc");
    let store = LocalDirStore::open(dir.0.join("store")).unwrap();
    let cap = 2 * DEFAULT_LEAF_SIZE as usize;
    let opts = ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default().with_blob_cap(cap),
        ..Default::default()
    };

    let small = vec![0x11u8; cap - 1];
    let exact = vec![0x22u8; cap];
    let large: Vec<u8> = (0..(3 * DEFAULT_LEAF_SIZE as usize))
        .map(|i| (i % 251) as u8)
        .collect();

    let mut stream = Vec::new();
    stream.extend_from_slice(&frame(&small));
    stream.extend_from_slice(&frame(&exact));
    stream.extend_from_slice(&frame(&large));

    let res = put_files(&store, stream.as_slice(), &opts).unwrap();
    let total = (small.len() + exact.len() + large.len()) as u64;
    assert_eq!(res.stored, 3);
    assert_eq!(res.bytes, total);
    assert_eq!(res.store_put_bytes, total);

    let small_id = hash_data(&small);
    let exact_id = hash_data(&exact);
    let large_id = hash_data(&large);

    assert_eq!(
        PagerBlobStore::get_leaf_manifest_sidecar(&store, &small_id).unwrap(),
        None
    );
    assert_eq!(
        PagerBlobStore::get_leaf_manifest_sidecar(&store, &exact_id).unwrap(),
        None
    );
    let sidecar = PagerBlobStore::get_leaf_manifest_sidecar(&store, &large_id)
        .unwrap()
        .expect("upload strictly larger than blob_cap must persist a leaf-manifest sidecar");
    sidecar.verify_id(&large_id).unwrap();
    assert_eq!(sidecar.raw_len, large.len() as u64);
    assert_eq!(sidecar.leaf_size, DEFAULT_LEAF_SIZE);
    assert_eq!(sidecar.leaf_digests.len(), 3);
}

#[test]
fn pager_partial_read_of_large_context_upload_uses_sidecar_without_full_get() {
    let dir = TempDir::new("pg");
    let store = Arc::new(PagerTrackingStore {
        inner: LocalDirStore::open(dir.0.join("store")).unwrap(),
        data_gets: AtomicU64::new(0),
        sidecar_hits: AtomicU64::new(0),
    });
    let cap = 2 * DEFAULT_LEAF_SIZE as usize;
    let opts = ContextUploadOptions {
        ingest: rvisor_image::IngestOptions::default().with_blob_cap(cap),
        ..Default::default()
    };

    let large: Vec<u8> = (0..(3 * DEFAULT_LEAF_SIZE as usize))
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    put_files(store.as_ref(), frame(&large).as_slice(), &opts).unwrap();
    let entries = [file("blobs/large.bin", &large)];
    let (context_id, _) = committed(commit_context(store.as_ref(), &entries, &opts).unwrap());

    // Reset counters after upload/commit so only the cold pager partial read is measured.
    store.data_gets.store(0, Ordering::Relaxed);
    store.sidecar_hits.store(0, Ordering::Relaxed);

    let mut config = PagerConfig::new(dir.0.join("cache"));
    config.fetch_unit_bytes = DEFAULT_LEAF_SIZE as usize;
    let daemon = PagerDaemon::new(config, Arc::clone(&store) as Arc<dyn PagerBlobStore>).unwrap();
    let job = JobId::new(1, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    let socket = daemon.bind_unix(dir.0.join("pager.sock")).unwrap();
    let pager = PagerClientBlobStore::new(PagerClient::connect_unix(job, socket).unwrap());

    let reader = ImageReader::load(&pager, &context_id).unwrap();
    let ino = reader.resolve_path("blobs/large.bin").unwrap().unwrap();
    let page = reader.read_file_range(&pager, ino, 0, 4096).unwrap();

    assert_eq!(page, &large[..4096]);
    assert!(
        store.sidecar_hits.load(Ordering::Relaxed) >= 1,
        "expected pager to use the leaf-manifest sidecar"
    );
    assert_eq!(
        store.data_gets.load(Ordering::Relaxed),
        0,
        "expected zero whole-blob data gets when reading a 4 KiB range"
    );
}
