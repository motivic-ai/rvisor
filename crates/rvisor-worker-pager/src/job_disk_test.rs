use super::*;
use std::sync::Arc;
use std::thread;

use rvisor_blob::{ExtentTreeNode, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::client::ResolvedRange;

struct LocalDirSource<'a>(&'a LocalDirStore);

impl BlobRangeSource for LocalDirSource<'_> {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        let _ = (offset, len);
        let path = self.0.blob_path(&blob_id)?;
        match File::open(&path) {
            Ok(file) => {
                let total_len = file.metadata()?.len();
                Ok(Some(ResolvedRange {
                    file,
                    present_offset: 0,
                    present_len: total_len,
                    total_len,
                }))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(PagerError::Io(err)),
        }
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        _offset: u64,
        _len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        let path = self.0.blob_path(&blob_id)?;
        let file = File::open(&path)?;
        let total_len = file.metadata()?.len();
        Ok(ResolvedRange {
            file,
            present_offset: 0,
            present_len: total_len,
            total_len,
        })
    }
}

#[test]
fn job_disk_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<JobDisk>();
}

#[test]
fn dirty_bitmap_handles_word_boundaries_and_multiword_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let pages: u64 = 200; // spans 4 u64 words (0..64, 64..128, 128..192, 192..200)
    let total = pages * EXTENT_PAGE_SIZE;
    let base_path = tmp.path().join("base.img");
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    f.set_len(total).unwrap();
    let (tree, _) = write_disk_tree(&store, &f, DiskTreeWriteOptions::default()).unwrap();

    let disk = JobDisk::create(&f, tree, tmp.path().join("job.img")).unwrap();
    assert_eq!(disk.dirty_page_count(), 0);
    assert!(disk.dirty.ranges().is_empty());

    // Single byte in page 0 and single byte straddling page 63 -> 64.
    disk.write_at(10, &[1]).unwrap();
    disk.write_at(63 * EXTENT_PAGE_SIZE + 4095, &[2, 3])
        .unwrap();
    // Multi-word contiguous write covering pages 70..=195.
    let big = vec![0x7au8; (126 * EXTENT_PAGE_SIZE) as usize];
    disk.write_at(70 * EXTENT_PAGE_SIZE, &big).unwrap();
    // Last byte of the disk (page 199).
    disk.write_at(total - 1, &[0xff]).unwrap();
    // Duplicate write to page 0 is idempotent.
    disk.write_at(20, &[9]).unwrap();

    assert_eq!(
        disk.dirty.ranges(),
        vec![(0, 1), (63, 65), (70, 196), (199, 200)]
    );
    assert_eq!(disk.dirty_page_count(), 1 + 2 + 126 + 1);
}

#[test]
fn rejects_peer_runs_mismatched_base_len_and_root_id_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let mut src = LocalDirSource(&store);

    // Build a tree with a Peer run.
    let peer_leaf = ExtentTreeNode::Leaf {
        bucket_index: 0,
        runs: vec![ExtentRun {
            guest_offset: 0,
            len: EXTENT_PAGE_SIZE,
            source: ExtentSource::Peer {
                worker_id: 1,
                job_id: JobId::new(1, 1),
                placement_epoch: PlacementEpoch(1),
                src_offset: 0,
            },
        }],
    };
    let (peer_root, _) = store.put_index(&peer_leaf.to_envelope().unwrap()).unwrap();
    let peer_tree = ExtentTree::load(&store, peer_root, EXTENT_PAGE_SIZE).unwrap();

    let mat_dst = tmp.path().join("peer.img");
    assert!(matches!(
        materialize(&peer_tree, &mut src, &mat_dst),
        Err(PagerError::InvalidRequest(ref msg)) if msg.contains("Peer")
    ));
    assert!(!mat_dst.exists());

    // Mismatched base_file length vs base_tree.
    let base_path = tmp.path().join("base.img");
    let base_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    base_f.set_len(2 * EXTENT_PAGE_SIZE).unwrap();
    let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

    let wrong_path = tmp.path().join("wrong.img");
    let wrong_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&wrong_path)
        .unwrap();
    wrong_f.set_len(EXTENT_PAGE_SIZE).unwrap();

    let job_path = tmp.path().join("job.img");
    assert!(matches!(
        JobDisk::create(&wrong_f, tree.clone(), &job_path),
        Err(PagerError::InvalidRequest(_))
    ));
    assert!(!job_path.exists());

    // BaseDiskCache::ensure refuses mismatched root_id.
    let cache = BaseDiskCache::new(tmp.path().join("cache"));
    assert!(matches!(
        cache.ensure(peer_root, &tree, &mut src),
        Err(PagerError::InvalidRequest(_))
    ));
}

#[test]
fn concurrent_write_during_capture_is_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalDirStore::open(tmp.path().join("store")).unwrap());
    let total = 256 * 1024u64;
    let base_path = tmp.path().join("base.img");
    let base_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    base_f.set_len(total).unwrap();
    let (tree, _) =
        write_disk_tree(store.as_ref(), &base_f, DiskTreeWriteOptions::default()).unwrap();
    let disk = Arc::new(JobDisk::create(&base_f, tree, tmp.path().join("job.img")).unwrap());

    let writer_disk = Arc::clone(&disk);
    let writer = thread::spawn(move || {
        let page = [0x5au8; 4096];
        for iter in 0..200u64 {
            let off = ((iter * 7) % 64) * 4096;
            writer_disk.write_at(off, &page).unwrap();
        }
    });

    for _ in 0..10 {
        let (captured, _) = disk.capture(store.as_ref()).unwrap();
        assert_eq!(captured.total_size(), total);
        let bytes = captured
            .read_bytes(store.as_ref(), 0, total as usize)
            .unwrap();
        assert_eq!(bytes.len(), total as usize);
    }
    writer.join().expect("writer thread panicked");
}

#[test]
fn materialize_skips_leftover_tmp_file_without_removing_or_reusing_it() {
    let tmp = tempfile::tempdir().unwrap();
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let src_path = tmp.path().join("src.img");
    let src_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&src_path)
        .unwrap();
    let expected = vec![0x3cu8; 16 * 1024];
    src_f.write_all_at(&expected, 0).unwrap();
    let (tree, _) = write_disk_tree(&store, &src_f, DiskTreeWriteOptions::default()).unwrap();

    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let dst_path = out_dir.join("base.img");

    // Pre-create the exact first staging filename `materialize` would pick.
    let next_seq = TMP_SEQ.load(Ordering::Relaxed);
    let leftover_path = out_dir.join(format!(".base.img.tmp.{}.{next_seq}", std::process::id()));
    let sentinel = b"leftover-staging-file-must-survive";
    fs::write(&leftover_path, sentinel).unwrap();

    let mut src = LocalDirSource(&store);
    materialize(&tree, &mut src, &dst_path)
        .expect("materialize must retry past an existing temporary file");

    let mut got = vec![0u8; expected.len()];
    File::open(&dst_path)
        .unwrap()
        .read_exact_at(&mut got, 0)
        .unwrap();
    assert_eq!(got, expected);

    assert!(
        leftover_path.exists(),
        "materialize must not remove a pre-existing leftover temporary file"
    );
    assert_eq!(
        fs::read(&leftover_path).unwrap(),
        sentinel,
        "materialize must not reuse or modify a pre-existing leftover temporary file"
    );
}

#[test]
fn capture_with_options_validates_blob_cap_before_clean_fast_path() {
    let tmp = tempfile::tempdir().unwrap();
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let base_path = tmp.path().join("base.img");
    let base_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    base_f.set_len(16 * 1024).unwrap();
    let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

    let disk = JobDisk::create(&base_f, tree.clone(), tmp.path().join("job.img")).unwrap();
    assert_eq!(disk.dirty_page_count(), 0);

    for bad_cap in [1usize, 512, 4095, 4097] {
        let err = disk
            .capture_with_options(
                &store,
                DiskTreeWriteOptions {
                    blob_cap: bad_cap,
                    window_bytes: EXTENT_PAGE_SIZE as usize,
                },
            )
            .expect_err("invalid blob_cap must fail even when no pages are dirty");
        assert!(
            matches!(err, PagerError::InvalidRequest(_)),
            "unexpected error for bad_cap {bad_cap}: {err}"
        );
    }

    // blob_cap == 0 selects DEFAULT_BLOB_CAP and succeeds on the clean fast path.
    let (cap, stats) = disk
        .capture_with_options(
            &store,
            DiskTreeWriteOptions {
                blob_cap: 0,
                window_bytes: EXTENT_PAGE_SIZE as usize,
            },
        )
        .expect("blob_cap == 0 must succeed");
    assert_eq!(cap.root_blob(), tree.root_blob());
    assert_eq!(stats.total_bytes_written(), 0);
}
