#![forbid(unsafe_code)]

//! End-to-end integration tests for [`rvisor_worker_pager::job_disk`] against a real
//! [`PagerDaemon`] and [`LocalDirStore`].

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, DEFAULT_LEAF_SIZE, EXTENT_PAGE_SIZE, ExtentSource, ExtentTree,
    LeafManifest, LocalDirStore, MemoryStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    BaseDiskCache, BlobRangeSource, DiskTreeWriteOptions, JobDisk, PagerBlobStore, PagerClient,
    PagerConfig, PagerDaemon, PagerError, PlainBlobStore, ResolvedRange, SandboxRegistration,
    materialize, write_disk_tree,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-job-disk-{label}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn non_zero_pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u64 =
        0x9E37_79B9_7F4A_7C15 ^ u64::from(seed).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    for (i, b) in out.iter_mut().enumerate() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        let v = (state >> 56) as u8;
        *b = if v == 0 { 0x5A } else { v };
    }
    out
}

fn expected_leaf_manifests(
    store: &dyn BlobStore,
    tree: &ExtentTree,
) -> Vec<(BlobId, LeafManifest)> {
    let mut expected = Vec::new();
    let mut seen = HashSet::new();
    for run in tree.all_runs() {
        if let ExtentSource::Blob { blob_id, .. } = run.source
            && seen.insert(blob_id)
        {
            let data = store.get(&blob_id).expect("read data blob");
            let (computed_id, manifest) =
                LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE)
                    .expect("compute leaf manifest");
            assert_eq!(computed_id, blob_id);
            expected.push((blob_id, manifest));
        }
    }
    expected
}

fn setup_daemon(tmp: &TempDir) -> (Arc<LocalDirStore>, PagerDaemon, PathBuf, JobId) {
    let store_dir = tmp.path().join("store");
    let cache_dir = tmp.path().join("pager-cache");
    let sock_path = tmp.path().join("pager.sock");
    let backing = Arc::new(LocalDirStore::open(&store_dir).expect("open store"));
    let mut cfg = PagerConfig::new(&cache_dir);
    cfg.boot_id_override = Some("test-boot".into());
    let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>)
        .expect("start pager daemon");
    daemon.bind_unix(&sock_path).expect("bind unix");

    let job = JobId::new(101, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 9, PlacementEpoch(1)))
        .expect("register sandbox");

    (backing, daemon, sock_path, job)
}

fn read_entire_file(file: &File) -> Vec<u8> {
    let len = usize::try_from(file.metadata().expect("stat").len()).expect("len fits usize");
    let mut out = vec![0u8; len];
    if !out.is_empty() {
        file.read_exact_at(&mut out, 0).expect("read_exact_at");
    }
    out
}

fn allocated_bytes(path: &Path) -> u64 {
    fs::metadata(path).expect("stat").blocks() * 512
}

fn store_data_bytes(store: &LocalDirStore) -> u64 {
    store
        .list(Some(BlobClass::Data))
        .expect("list data blobs")
        .into_iter()
        .map(|(_, m)| m.size)
        .sum()
}

struct LocalDirRangeSource<'a> {
    store: &'a LocalDirStore,
    resolve_calls: u64,
    fail_after: Option<u64>,
}

impl<'a> LocalDirRangeSource<'a> {
    fn new(store: &'a LocalDirStore) -> Self {
        Self {
            store,
            resolve_calls: 0,
            fail_after: None,
        }
    }

    fn fail_after(store: &'a LocalDirStore, ok_calls: u64) -> Self {
        Self {
            store,
            resolve_calls: 0,
            fail_after: Some(ok_calls),
        }
    }
}

impl BlobRangeSource for LocalDirRangeSource<'_> {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        _offset: u64,
        _len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        let path = self.store.blob_path(&blob_id)?;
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
        self.resolve_calls += 1;
        if let Some(limit) = self.fail_after
            && self.resolve_calls > limit
        {
            return Err(PagerError::Io(io::Error::other(
                "injected mid-materialize range failure",
            )));
        }
        let path = self.store.blob_path(&blob_id)?;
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

/// Build a patterned 16 MiB sparse image with:
/// - allocated data at `[0..128 KiB)` containing 32 KiB of explicit zero pages inside it
///   (`[32 KiB..64 KiB)`),
/// - a large multi-MiB hole `[128 KiB..6 MiB)`,
/// - allocated data at `[6 MiB..6 MiB + 96 KiB)`,
/// - a large hole `[6 MiB + 96 KiB..16 MiB - 4 KiB)`,
/// - a non-zero final 4 KiB page at `[16 MiB - 4 KiB..16 MiB)`.
///
/// Returns `(file, expected_bytes, expected_nonzero_bytes)`.
fn build_patterned_sparse_file(path: &Path) -> (File, Vec<u8>, u64) {
    let total = 16 * 1024 * 1024usize;
    let mut expected = vec![0u8; total];

    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .expect("create sparse file");
    f.set_len(total as u64).expect("set_len");

    // Region 1: [0..128 KiB) written contiguously, with 32 KiB of zeros in the middle.
    let mut r1 = vec![0u8; 128 * 1024];
    r1[0..32 * 1024].copy_from_slice(&non_zero_pattern(32 * 1024, 1));
    // [32 KiB..64 KiB) remains explicit zeros inside allocated data.
    r1[64 * 1024..128 * 1024].copy_from_slice(&non_zero_pattern(64 * 1024, 2));
    f.write_all_at(&r1, 0).expect("write r1");
    expected[0..128 * 1024].copy_from_slice(&r1);

    // Region 2: [6 MiB..6 MiB + 96 KiB) after a big hole.
    let r2_off = 6 * 1024 * 1024usize;
    let r2 = non_zero_pattern(96 * 1024, 3);
    f.write_all_at(&r2, r2_off as u64).expect("write r2");
    expected[r2_off..r2_off + r2.len()].copy_from_slice(&r2);

    // Region 3: non-zero last page [16 MiB - 4 KiB..16 MiB).
    let last_off = total - EXTENT_PAGE_SIZE as usize;
    let last = non_zero_pattern(EXTENT_PAGE_SIZE as usize, 4);
    f.write_all_at(&last, last_off as u64).expect("write last");
    expected[last_off..total].copy_from_slice(&last);

    let nonzero_bytes = (32 + 64 + 96 + 4) * 1024u64;
    (f, expected, nonzero_bytes)
}

#[test]
fn rewriting_a_tree_from_a_store_without_sidecars_backfills_the_manifests_in_memory() {
    let tmp = TempDir::new("backfill");
    let (image, expected, _) = build_patterned_sparse_file(&tmp.path().join("disk"));
    let options = DiskTreeWriteOptions {
        blob_cap: 64 * 1024,
        ..Default::default()
    };
    let plain = PlainBlobStore(MemoryStore::new());
    let (original, _) = write_disk_tree(&plain, &image, options).unwrap();
    let loaded = ExtentTree::load(&plain, original.root_blob(), expected.len() as u64).unwrap();
    assert_eq!(
        loaded.read_bytes(&plain, 0, expected.len()).unwrap(),
        expected
    );

    let (rewritten, _) = write_disk_tree(&plain.0, &image, options).unwrap();
    assert_eq!(rewritten, original);
    for (id, manifest) in expected_leaf_manifests(&plain.0, &rewritten) {
        // MemoryStore derives a missing sidecar from the blob. Make that fallback fail.
        plain.0.put(&id, &[]).unwrap();
        assert_eq!(
            plain.0.get_leaf_manifest_sidecar(&id).unwrap(),
            Some(manifest)
        );
    }
}

// ---------------------------------------------------------------------------
// 1. Round trip through real PagerDaemon, sparse allocation, zero blobs, window invariance
// ---------------------------------------------------------------------------

#[test]
fn job_disk_round_trip_sparse_through_real_daemon_and_window_invariance() {
    let tmp = TempDir::new("round-trip");
    let (backing, _daemon, sock_path, job) = setup_daemon(&tmp);

    let src_path = tmp.path().join("source.img");
    let (src_file, expected, nonzero_bytes) = build_patterned_sparse_file(&src_path);

    // Write tree with 64 KiB blob_cap and 20 KiB window size.
    let opts_small_win = DiskTreeWriteOptions {
        blob_cap: 64 * 1024,
        window_bytes: 20 * 1024,
    };
    let (tree_a, stats_a) =
        write_disk_tree(backing.as_ref(), &src_file, opts_small_win).expect("write tree_a");

    // Same file written with a larger 512 KiB window size produces the exact same root ID.
    let store_b = LocalDirStore::open(tmp.path().join("store-b")).expect("open store_b");
    let opts_big_win = DiskTreeWriteOptions {
        blob_cap: 64 * 1024,
        window_bytes: 512 * 1024,
    };
    let (tree_b, _stats_b) =
        write_disk_tree(&store_b, &src_file, opts_big_win).expect("write tree_b");
    assert_eq!(tree_a.root_blob(), tree_b.root_blob());
    assert_eq!(tree_a, tree_b);

    // Store holds ONLY non-zero page bytes (no blob data for zero runs or interior zero pages).
    assert_eq!(stats_a.total_bytes, expected.len() as u64);
    assert_eq!(stats_a.extent.data_bytes_written, nonzero_bytes);
    assert_eq!(store_data_bytes(backing.as_ref()), nonzero_bytes);
    assert!(
        stats_a.zero_data_bytes_skipped >= 32 * 1024,
        "expected interior 32 KiB zero pages to be skipped, got {}",
        stats_a.zero_data_bytes_skipped
    );

    for (id, manifest) in expected_leaf_manifests(backing.as_ref(), &tree_a) {
        assert_eq!(
            backing.get_leaf_manifest_sidecar(&id).unwrap(),
            Some(manifest)
        );
    }

    // Materialise through the real PagerDaemon + PagerClient.
    let mut client = PagerClient::connect_unix(job, &sock_path).expect("connect pager");
    let mat_path = tmp.path().join("materialized.img");
    let mat_stats = materialize(&tree_a, &mut client, &mat_path).expect("materialize");
    assert_eq!(mat_stats.total_bytes, expected.len() as u64);
    assert_eq!(mat_stats.data_bytes_written, nonzero_bytes);
    assert_eq!(
        mat_stats.zero_bytes_skipped,
        expected.len() as u64 - nonzero_bytes
    );

    let mat_file = File::open(&mat_path).expect("open materialized");
    assert_eq!(read_entire_file(&mat_file), expected);

    // Materialised file stays sparse: allocated blocks close to data size, far below 16 MiB.
    let mat_alloc = allocated_bytes(&mat_path);
    assert!(
        mat_alloc <= nonzero_bytes + 512 * 1024,
        "materialised file allocated {mat_alloc} bytes for {nonzero_bytes} data bytes (logical {})",
        expected.len()
    );
    assert!(
        mat_alloc < (expected.len() as u64) / 4,
        "materialised file appears dense: allocated {mat_alloc} bytes for {} logical bytes",
        expected.len()
    );

    // BaseDiskCache::ensure materialises once, then serves the cached file without hitting source.
    let cache = BaseDiskCache::new(tmp.path().join("base-cache"));
    let cached_f1 = cache
        .ensure(tree_a.root_blob(), &tree_a, &mut client)
        .expect("ensure miss");
    assert_eq!(read_entire_file(&cached_f1), expected);

    let mut failing_source = LocalDirRangeSource::fail_after(backing.as_ref(), 0);
    let cached_f2 = cache
        .ensure(tree_a.root_blob(), &tree_a, &mut failing_source)
        .expect("ensure hit must not call source");
    assert_eq!(failing_source.resolve_calls, 0);
    assert_eq!(read_entire_file(&cached_f2), expected);
}

// ---------------------------------------------------------------------------
// 2. Non-4KiB length refused by name; empty and all-zero disks work
// ---------------------------------------------------------------------------

#[test]
fn job_disk_rejects_unaligned_length_and_supports_empty_and_all_zero_disks() {
    let tmp = TempDir::new("lengths");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");

    for bad_len in [1u64, 512, 4095, 4097, 8192 + 512] {
        let path = tmp.path().join(format!("bad-{bad_len}.img"));
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        f.set_len(bad_len).unwrap();
        let err = write_disk_tree(&store, &f, DiskTreeWriteOptions::default())
            .expect_err("unaligned length must be refused");
        let msg = err.to_string();
        assert!(
            matches!(err, PagerError::InvalidRequest(_))
                && msg.contains("4096")
                && msg.contains(&bad_len.to_string()),
            "unexpected error for len {bad_len}: {msg}"
        );
    }

    // All-zero sparse disk (8 MiB) stores zero data blobs and materialises sparsely.
    let sparse_zero_path = tmp.path().join("zero-sparse.img");
    let sparse_zero = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&sparse_zero_path)
        .unwrap();
    sparse_zero.set_len(8 * 1024 * 1024).unwrap();
    let (z_tree, z_stats) =
        write_disk_tree(&store, &sparse_zero, DiskTreeWriteOptions::default()).unwrap();
    assert_eq!(z_stats.extent.data_blobs_written, 0);
    assert_eq!(z_stats.extent.data_bytes_written, 0);
    assert_eq!(store_data_bytes(&store), 0);
    assert!(z_tree.all_runs().is_empty());

    // Dense all-zero disk of the same size produces the exact same root ID.
    let dense_zero_path = tmp.path().join("zero-dense.img");
    let dense_zero = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&dense_zero_path)
        .unwrap();
    dense_zero.write_all_at(&vec![0u8; 64 * 1024], 0).unwrap();
    let (zd_tree, _) =
        write_disk_tree(&store, &dense_zero, DiskTreeWriteOptions::default()).unwrap();
    let sparse_64k_path = tmp.path().join("zero-sparse-64k.img");
    let sparse_64k = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&sparse_64k_path)
        .unwrap();
    sparse_64k.set_len(64 * 1024).unwrap();
    let (zs_tree, _) =
        write_disk_tree(&store, &sparse_64k, DiskTreeWriteOptions::default()).unwrap();
    assert_eq!(zd_tree.root_blob(), zs_tree.root_blob());
    assert_eq!(store_data_bytes(&store), 0);

    // Materialise and create JobDisk on the all-zero 8 MiB disk.
    let mut src = LocalDirRangeSource::new(&store);
    let mat_zero = tmp.path().join("mat-zero.img");
    let mstats = materialize(&z_tree, &mut src, &mat_zero).unwrap();
    assert_eq!(mstats.data_bytes_written, 0);
    assert_eq!(mstats.range_fetches, 0);
    assert!(allocated_bytes(&mat_zero) <= 64 * 1024);

    let z_base = File::open(&mat_zero).unwrap();
    let z_job = JobDisk::create(&z_base, z_tree, tmp.path().join("z-job.img")).unwrap();
    assert_eq!(z_job.len(), 8 * 1024 * 1024);
    assert!(!z_job.is_empty());
    let mut page = [0xffu8; 4096];
    z_job.read_at(4 * 1024 * 1024, &mut page).unwrap();
    assert_eq!(page, [0u8; 4096]);

    // Zero-length disk (0 bytes) also works cleanly.
    let empty_path = tmp.path().join("empty.img");
    let empty_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&empty_path)
        .unwrap();
    let (empty_tree, _) =
        write_disk_tree(&store, &empty_f, DiskTreeWriteOptions::default()).unwrap();
    assert_eq!(empty_tree.total_size(), 0);
    let empty_mat = tmp.path().join("empty-mat.img");
    materialize(&empty_tree, &mut src, &empty_mat).unwrap();
    let empty_base = File::open(&empty_mat).unwrap();
    let empty_job = JobDisk::create(&empty_base, empty_tree, tmp.path().join("e-job.img")).unwrap();
    assert!(empty_job.is_empty());
    empty_job.read_at(0, &mut []).unwrap();
    empty_job.write_at(0, &[]).unwrap();
    assert!(empty_job.read_at(0, &mut [0]).is_err());
    assert!(empty_job.write_at(0, &[1]).is_err());
}

// ---------------------------------------------------------------------------
// 3. JobDisk reads, writes, straddling/end writes, bounds, isolation, sparse copy
// ---------------------------------------------------------------------------

#[test]
fn job_disk_reads_writes_isolation_bounds_and_sparse_copy() {
    let tmp = TempDir::new("rw-isolation");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_path = tmp.path().join("src.img");
    let (src_file, expected_base, nonzero_bytes) = build_patterned_sparse_file(&src_path);
    let (base_tree, _) = write_disk_tree(&store, &src_file, DiskTreeWriteOptions::default())
        .expect("write base tree");

    let cache = BaseDiskCache::new(tmp.path().join("base-cache"));
    let mut src = LocalDirRangeSource::new(&store);
    let base_file = cache
        .ensure(base_tree.root_blob(), &base_tree, &mut src)
        .expect("ensure base");
    let base_path = cache
        .path_for(base_tree.root_blob(), base_tree.total_size())
        .expect("path_for");

    let job_a_path = tmp.path().join("job-a.img");
    let job_b_path = tmp.path().join("job-b.img");
    let job_a = JobDisk::create(&base_file, base_tree.clone(), &job_a_path).expect("create job_a");
    let job_b = JobDisk::create(&base_file, base_tree.clone(), &job_b_path).expect("create job_b");

    // Copy allocates about the data size, not 16 MiB.
    let copy_alloc = allocated_bytes(&job_a_path);
    assert!(
        copy_alloc <= nonzero_bytes + 512 * 1024,
        "job copy allocated {copy_alloc} bytes for {nonzero_bytes} data bytes"
    );
    assert!(copy_alloc < (expected_base.len() as u64) / 4);

    // Reads see the exact base contents.
    let mut full_a = vec![0u8; expected_base.len()];
    job_a.read_at(0, &mut full_a).expect("read full a");
    assert_eq!(full_a, expected_base);

    // Straddling write across pages 1 and 2, plus write at the very end of the disk.
    let straddle_off = EXTENT_PAGE_SIZE - 128;
    let straddle_data = non_zero_pattern(512, 71);
    job_a
        .write_at(straddle_off, &straddle_data)
        .expect("straddle write");

    let tail_off = job_a.len() - 512;
    let tail_data = non_zero_pattern(512, 72);
    job_a.write_at(tail_off, &tail_data).expect("tail write");
    job_a.flush().expect("flush");

    let mut got_straddle = vec![0u8; straddle_data.len()];
    job_a
        .read_at(straddle_off, &mut got_straddle)
        .expect("read straddle");
    assert_eq!(got_straddle, straddle_data);

    let mut got_tail = vec![0u8; tail_data.len()];
    job_a.read_at(tail_off, &mut got_tail).expect("read tail");
    assert_eq!(got_tail, tail_data);

    // Out-of-range reads and writes fail without side effects.
    let dirty_before = job_a.dirty_page_count();
    let disk_len = job_a.len();
    assert_eq!(
        job_a
            .read_at(disk_len - 16, &mut [0u8; 32])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        job_a
            .read_at(u64::MAX - 4, &mut [0u8; 8])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        job_a.write_at(disk_len, &[0xee; 4]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        job_a
            .write_at(disk_len - 16, &[0xee; 32])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        job_a.write_at(u64::MAX - 4, &[0xee; 8]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(job_a.dirty_page_count(), dirty_before);
    assert_eq!(fs::metadata(&job_a_path).unwrap().len(), disk_len);
    let mut tail_check = vec![0u8; tail_data.len()];
    job_a.read_at(tail_off, &mut tail_check).unwrap();
    assert_eq!(tail_check, tail_data);

    // Base file is completely unchanged by writes to job_a.
    assert_eq!(
        read_entire_file(&File::open(&base_path).unwrap()),
        expected_base
    );

    // job_b does not see job_a's writes, and job_a does not see job_b's writes.
    let mut b_straddle = vec![0u8; straddle_data.len()];
    job_b.read_at(straddle_off, &mut b_straddle).unwrap();
    assert_eq!(
        b_straddle,
        expected_base[straddle_off as usize..straddle_off as usize + straddle_data.len()]
    );

    let b_write = non_zero_pattern(4096, 88);
    job_b.write_at(2 * 1024 * 1024, &b_write).unwrap();
    let mut a_check = vec![0xffu8; 4096];
    job_a.read_at(2 * 1024 * 1024, &mut a_check).unwrap();
    assert_eq!(a_check, vec![0u8; 4096]);
}

// ---------------------------------------------------------------------------
// 4. Capture, store delta sizing, idempotent repeat capture, restore/clone, zeroing
// ---------------------------------------------------------------------------

#[test]
fn job_disk_capture_restore_clone_and_zeroing() {
    let tmp = TempDir::new("capture");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_path = tmp.path().join("src.img");
    let (src_file, expected_base, _) = build_patterned_sparse_file(&src_path);
    let (base_tree, _) = write_disk_tree(
        &store,
        &src_file,
        DiskTreeWriteOptions {
            blob_cap: 128 * 1024,
            window_bytes: 256 * 1024,
        },
    )
    .expect("write base");

    let cache = BaseDiskCache::new(tmp.path().join("base-cache"));
    let mut src = LocalDirRangeSource::new(&store);
    let base_file = cache
        .ensure(base_tree.root_blob(), &base_tree, &mut src)
        .expect("ensure base");
    let job = JobDisk::create(&base_file, base_tree.clone(), tmp.path().join("job1.img"))
        .expect("create job1");

    // Capture with no writes returns base root ID and writes nothing to store.
    let data_bytes_before = store_data_bytes(&store);
    let all_blobs_before = store.list(None).unwrap().len();
    let (cap0, stats0) = job.capture(&store).expect("capture0");
    assert_eq!(cap0.root_blob(), base_tree.root_blob());
    assert_eq!(stats0.total_bytes_written(), 0);
    assert_eq!(store_data_bytes(&store), data_bytes_before);
    assert_eq!(store.list(None).unwrap().len(), all_blobs_before);

    // Perform writes:
    // - 512 bytes straddling pages 0 and 1 (2 dirty pages = 8 KiB)
    // - 16 KiB into a previously-hole region at 3 MiB (4 dirty pages = 16 KiB)
    // - overwrite previously non-zero page at 6 MiB with all zeros (1 dirty page, stores 0 data!)
    let mut expected_cap1 = expected_base.clone();
    let w1 = non_zero_pattern(512, 91);
    let w1_off = EXTENT_PAGE_SIZE - 256;
    job.write_at(w1_off, &w1).unwrap();
    expected_cap1[w1_off as usize..w1_off as usize + w1.len()].copy_from_slice(&w1);

    let w2 = non_zero_pattern(16 * 1024, 92);
    let w2_off = 3 * 1024 * 1024u64;
    job.write_at(w2_off, &w2).unwrap();
    expected_cap1[w2_off as usize..w2_off as usize + w2.len()].copy_from_slice(&w2);

    let zero_off = 6 * 1024 * 1024u64;
    job.write_at(zero_off, &[0u8; 4096]).unwrap();
    expected_cap1[zero_off as usize..zero_off as usize + 4096].fill(0);

    let (cap1, stats1) = job.capture(&store).expect("capture1");
    assert_ne!(cap1.root_blob(), base_tree.root_blob());
    // 2 pages (8 KiB) + 4 pages (16 KiB) = 24 KiB written as data; zeroed page stored 0 data!
    let expected_delta_data = (2 + 4) * EXTENT_PAGE_SIZE;
    assert_eq!(stats1.data_bytes_written, expected_delta_data);
    assert_eq!(
        store_data_bytes(&store) - data_bytes_before,
        expected_delta_data
    );
    assert!(stats1.subtrees_reused > 0);
    // Verify the zeroed page is genuinely a zero run in cap1.
    let zero_runs = cap1.resolve_range(zero_off, EXTENT_PAGE_SIZE).unwrap();
    assert_eq!(zero_runs.len(), 1);
    assert_eq!(zero_runs[0].source, ExtentSource::Zero);
    // Verify full byte equality via ExtentTree::read_bytes.
    assert_eq!(
        cap1.read_bytes(&store, 0, expected_cap1.len()).unwrap(),
        expected_cap1
    );

    // Second capture without new writes does not clear the dirty set and yields the same root ID.
    let (cap1_repeat, _) = job.capture(&store).expect("capture1 repeat");
    assert_eq!(cap1_repeat.root_blob(), cap1.root_blob());

    // Restore / clone from cap1 through BaseDiskCache::ensure + JobDisk::create.
    let cap1_base = cache
        .ensure(cap1.root_blob(), &cap1, &mut src)
        .expect("ensure cap1");
    let job2 = JobDisk::create(&cap1_base, cap1.clone(), tmp.path().join("job2.img"))
        .expect("create job2");
    let mut got_job2 = vec![0u8; expected_cap1.len()];
    job2.read_at(0, &mut got_job2).unwrap();
    assert_eq!(got_job2, expected_cap1);

    // Write 1 new 4 KiB page on job2 and capture again: shares untouched subtrees with cap1.
    let data_bytes_before_cap2 = store_data_bytes(&store);
    let w3 = non_zero_pattern(4096, 93);
    let w3_off = 10 * 1024 * 1024u64;
    job2.write_at(w3_off, &w3).unwrap();
    let mut expected_cap2 = expected_cap1;
    expected_cap2[w3_off as usize..w3_off as usize + 4096].copy_from_slice(&w3);

    let (cap2, stats2) = job2.capture(&store).expect("capture2");
    assert_eq!(stats2.data_bytes_written, EXTENT_PAGE_SIZE);
    assert_eq!(
        store_data_bytes(&store) - data_bytes_before_cap2,
        EXTENT_PAGE_SIZE
    );
    assert_eq!(stats2.subtrees_reused, cap1.leaf_count());
    assert_eq!(
        cap2.read_bytes(&store, 0, expected_cap2.len()).unwrap(),
        expected_cap2
    );
}

// ---------------------------------------------------------------------------
// 5. Crash safety of materialize and concurrent BaseDiskCache::ensure
// ---------------------------------------------------------------------------

#[test]
fn job_disk_materialize_crash_safety_and_concurrent_ensure() {
    let tmp = TempDir::new("crash-safety");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("store")).expect("open store"));
    let src_path = tmp.path().join("src.img");
    let (src_file, expected, _) = build_patterned_sparse_file(&src_path);
    // Small 64 KiB blob cap guarantees multiple distinct blobs & multiple resolve_range calls.
    let (tree, stats) = write_disk_tree(
        store.as_ref(),
        &src_file,
        DiskTreeWriteOptions {
            blob_cap: 64 * 1024,
            window_bytes: 64 * 1024,
        },
    )
    .expect("write tree");
    assert!(stats.extent.data_blobs_written >= 3);

    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let dst_path = out_dir.join("disk.img");

    // Fail after 2 successful range fetches: final path absent and zero temp files left behind.
    let mut failing = LocalDirRangeSource::fail_after(store.as_ref(), 2);
    assert!(materialize(&tree, &mut failing, &dst_path).is_err());
    assert!(!dst_path.exists());
    let leftover: Vec<_> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        leftover.is_empty(),
        "expected no leftover temporary files, found: {leftover:?}"
    );

    // A second call with a working source succeeds cleanly.
    let mut ok_src = LocalDirRangeSource::new(store.as_ref());
    materialize(&tree, &mut ok_src, &dst_path).expect("second materialize");
    assert_eq!(read_entire_file(&File::open(&dst_path).unwrap()), expected);

    // Concurrent BaseDiskCache::ensure from 4 threads on a cold cache directory.
    let cache = Arc::new(BaseDiskCache::new(tmp.path().join("concurrent-cache")));
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let store = Arc::clone(&store);
            let cache = Arc::clone(&cache);
            let tree = tree.clone();
            let barrier = Arc::clone(&barrier);
            let expected = expected.clone();
            thread::spawn(move || {
                let mut src = LocalDirRangeSource::new(store.as_ref());
                barrier.wait();
                let f = cache.ensure(tree.root_blob(), &tree, &mut src).unwrap();
                assert_eq!(read_entire_file(&f), expected);
            })
        })
        .collect();
    for h in handles {
        h.join().expect("ensure thread panicked");
    }

    // Only the one final cached file should exist in the cache directory (no stray temp files).
    let entries: Vec<_> = fs::read_dir(cache.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries.len(), 1, "unexpected cache entries: {entries:?}");
}

// ---------------------------------------------------------------------------
// 6. Drop removes private file; keep() preserves it
// ---------------------------------------------------------------------------

#[test]
fn job_disk_drop_removes_file_unless_keep_called() {
    let tmp = TempDir::new("drop-keep");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let base_path = tmp.path().join("base.img");
    let base_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    base_f.set_len(16 * 1024).unwrap();
    let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

    // Default drop removes the file.
    let drop_path = tmp.path().join("dropped.img");
    {
        let disk = JobDisk::create(&base_f, tree.clone(), &drop_path).unwrap();
        disk.write_at(0, b"ephemeral").unwrap();
        assert!(drop_path.exists());
    }
    assert!(!drop_path.exists(), "JobDisk::drop must unlink file");

    // Calling keep() preserves the file and its written bytes.
    let keep_path = tmp.path().join("kept.img");
    {
        let disk = JobDisk::create(&base_f, tree, &keep_path).unwrap();
        disk.write_at(0, b"preserved").unwrap();
        disk.keep();
    }
    assert!(keep_path.exists(), "keep() must prevent unlink on drop");
    let mut got = [0u8; 9];
    File::open(&keep_path)
        .unwrap()
        .read_exact_at(&mut got, 0)
        .unwrap();
    assert_eq!(&got, b"preserved");
}

// ---------------------------------------------------------------------------
// 7. JobDisk::create refuses an existing path without removing or modifying it
// ---------------------------------------------------------------------------

#[test]
fn job_disk_create_existing_path_returns_already_exists_and_preserves_file() {
    let tmp = TempDir::new("create-existing");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let base_path = tmp.path().join("base.img");
    let base_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&base_path)
        .unwrap();
    base_f.set_len(16 * 1024).unwrap();
    let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

    let existing_path = tmp.path().join("existing.img");
    let sentinel = non_zero_pattern(16 * 1024, 55);
    fs::write(&existing_path, &sentinel).unwrap();

    let err = JobDisk::create(&base_f, tree, &existing_path)
        .expect_err("JobDisk::create on an existing path must fail");
    assert!(
        matches!(err, PagerError::Io(ref io_err) if io_err.kind() == ErrorKind::AlreadyExists),
        "expected AlreadyExists, got {err:?}"
    );
    assert!(
        existing_path.exists(),
        "JobDisk::create must not unlink a pre-existing file on AlreadyExists"
    );
    assert_eq!(
        fs::read(&existing_path).unwrap(),
        sentinel,
        "pre-existing file bytes must remain intact"
    );
}

// ---------------------------------------------------------------------------
// 8. Materialised base files are marked read-only (0o444)
// ---------------------------------------------------------------------------

#[test]
fn job_disk_materialized_base_is_read_only() {
    let tmp = TempDir::new("readonly-base");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_path = tmp.path().join("src.img");
    let src_f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&src_path)
        .unwrap();
    src_f.write_all_at(&non_zero_pattern(8192, 19), 0).unwrap();
    let (tree, _) = write_disk_tree(&store, &src_f, DiskTreeWriteOptions::default()).unwrap();

    let mut src = LocalDirRangeSource::new(&store);
    let mat_path = tmp.path().join("mat.img");
    materialize(&tree, &mut src, &mat_path).expect("materialize");
    assert_eq!(fs::metadata(&mat_path).unwrap().mode() & 0o777, 0o444);

    let cache = BaseDiskCache::new(tmp.path().join("cache"));
    let _f = cache
        .ensure(tree.root_blob(), &tree, &mut src)
        .expect("ensure");
    let cached_path = cache.path_for(tree.root_blob(), tree.total_size()).unwrap();
    assert_eq!(fs::metadata(&cached_path).unwrap().mode() & 0o777, 0o444);
}

// ---------------------------------------------------------------------------
// 9. Two disks with one root and different lengths share a cache
// ---------------------------------------------------------------------------

#[test]
fn base_disk_cache_keeps_disks_of_one_root_and_different_lengths_apart() {
    let tmp = TempDir::new("same-root");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let trees: Vec<_> = [4096u64, 8192]
        .into_iter()
        .map(|len| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(tmp.path().join(format!("zero-{len}.img")))
                .unwrap();
            file.set_len(len).unwrap();
            write_disk_tree(&store, &file, DiskTreeWriteOptions::default())
                .unwrap()
                .0
        })
        .collect();
    assert_eq!(trees[0].root_blob(), trees[1].root_blob());

    let cache = BaseDiskCache::new(tmp.path().join("cache"));
    let mut src = LocalDirRangeSource::new(&store);
    for tree in trees.iter().chain(&trees) {
        let base = cache.ensure(tree.root_blob(), tree, &mut src).unwrap();
        assert_eq!(base.metadata().unwrap().len(), tree.total_size());
    }
}

// ---------------------------------------------------------------------------
// 10. JobDisk::capture stores leaf-manifest sidecars for new delta blobs only
// ---------------------------------------------------------------------------

#[test]
fn job_disk_capture_writes_sidecars_for_new_delta_blobs_only() {
    let tmp = TempDir::new("capture-sidecars");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_path = tmp.path().join("src.img");
    let (src_file, _, _) = build_patterned_sparse_file(&src_path);
    let opts = DiskTreeWriteOptions {
        blob_cap: 64 * 1024,
        window_bytes: 64 * 1024,
    };
    let (base_tree, _) = write_disk_tree(&store, &src_file, opts).expect("write base tree");
    let base_blobs: HashSet<BlobId> = expected_leaf_manifests(&store, &base_tree)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert!(!base_blobs.is_empty());

    // Remove base sidecars so we can verify that clean capture writes nothing and dirty capture
    // writes sidecars only for newly created delta data blobs, never rewriting unchanged base ones.
    fs::remove_dir_all(store.root().join("lm")).expect("remove base sidecars");

    let cache = BaseDiskCache::new(tmp.path().join("base-cache"));
    let mut src = LocalDirRangeSource::new(&store);
    let base_file = cache
        .ensure(base_tree.root_blob(), &base_tree, &mut src)
        .expect("ensure base");
    let job = JobDisk::create(&base_file, base_tree.clone(), tmp.path().join("job.img"))
        .expect("create job");

    // Clean capture writes no blobs and no sidecars.
    let blobs_before = store.list(None).expect("list").len();
    let (clean_tree, clean_stats) = job.capture(&store).expect("clean capture");
    assert_eq!(clean_tree.root_blob(), base_tree.root_blob());
    assert_eq!(clean_stats.data_blobs_written, 0);
    assert_eq!(store.list(None).expect("list").len(), blobs_before);
    for id in &base_blobs {
        assert_eq!(store.get_leaf_manifest_sidecar(id).unwrap(), None);
    }

    // Dirty two regions totalling 112 KiB (> 64 KiB blob_cap -> 2 delta data blobs) plus a zeroed
    // page (which must not produce a data blob).
    job.write_at(1024 * 1024, &non_zero_pattern(64 * 1024, 31))
        .expect("write delta 1");
    job.write_at(4 * 1024 * 1024, &non_zero_pattern(48 * 1024, 32))
        .expect("write delta 2");
    job.write_at(6 * 1024 * 1024, &[0u8; 4096])
        .expect("write zero override");

    let (cap1, stats1) = job
        .capture_with_options(&store, opts)
        .expect("capture_with_options");
    assert_eq!(stats1.data_blobs_written, 2);

    let mut new_blobs_cap1 = 0usize;
    let mut reused_base_blobs = 0usize;
    for (id, manifest) in expected_leaf_manifests(&store, &cap1) {
        if base_blobs.contains(&id) {
            reused_base_blobs += 1;
            assert_eq!(
                store.get_leaf_manifest_sidecar(&id).unwrap(),
                None,
                "capture must not rewrite sidecars for unchanged base blobs"
            );
        } else {
            new_blobs_cap1 += 1;
            assert_eq!(
                store.get_leaf_manifest_sidecar(&id).unwrap(),
                Some(manifest),
                "capture must store a verified leaf manifest sidecar for each new delta data blob"
            );
        }
    }
    assert_eq!(new_blobs_cap1, stats1.data_blobs_written);
    assert!(reused_base_blobs > 0);

    // Default-options capture (`JobDisk::capture`) also writes the sidecar for its new delta blob.
    job.write_at(8 * 1024 * 1024, &non_zero_pattern(16 * 1024, 33))
        .expect("write delta 3");
    let (cap2, stats2) = job.capture(&store).expect("default capture");
    assert_eq!(stats2.data_blobs_written, 1);
    let mut new_blobs_cap2 = 0usize;
    for (id, manifest) in expected_leaf_manifests(&store, &cap2) {
        if !base_blobs.contains(&id) {
            new_blobs_cap2 += 1;
            assert_eq!(
                store.get_leaf_manifest_sidecar(&id).unwrap(),
                Some(manifest),
                "default capture must store a verified leaf manifest sidecar"
            );
        }
    }
    assert_eq!(new_blobs_cap2, stats2.data_blobs_written);

    // Stores without sidecars (PlainBlobStore) still succeed cleanly.
    let plain = PlainBlobStore(MemoryStore::new());
    let (plain_tree, plain_stats) = job.capture(&plain).expect("plain store capture");
    assert_eq!(plain_stats.data_blobs_written, 1);
    assert_eq!(plain_tree.root_blob(), cap2.root_blob());
}
