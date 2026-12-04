//! Unit tests for snapshot extent trees, manifests, and family arenas.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::BlobClass;

use crate::store::{BlobMeta, LocalDirStore};

use super::family_arena::count_dir_files;
use super::*;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-blob-snapshot-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn family_arena_exists_checks_fail_closed_on_enotdir() {
    let tmp = TestTempDir::new("arena-enotdir");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
    let fid = FamilyId(7);

    // Truly absent family returns empty usage / zero purged.
    assert_eq!(arena.family_usage(fid).unwrap(), (0, 0));
    let purged = arena.delete_family_prefix(fid).unwrap();
    assert_eq!(purged.blobs_removed, 0);
    assert_eq!(purged.bytes_removed, 0);

    // Replace `families/` parent directory with a regular file so stat on `families/7`
    // fails with ENOTDIR (works deterministically even when running as root).
    let families_dir = arena.family_dir(fid).parent().unwrap().to_path_buf();
    fs::remove_dir_all(&families_dir).unwrap();
    fs::write(&families_dir, b"not a directory").unwrap();

    assert!(
        matches!(arena.family_usage(fid), Err(BlobError::Io(_))),
        "family_usage must propagate ENOTDIR instead of returning Ok((0, 0))"
    );
    assert!(
        matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(_))),
        "delete_family_prefix must propagate ENOTDIR instead of returning Ok(0)"
    );

    // Also verify `count_dir_files` fails closed when given a regular file (ENOTDIR on subdirs).
    assert!(
        matches!(count_dir_files(&families_dir), Err(BlobError::Io(_))),
        "count_dir_files must propagate ENOTDIR instead of skipping subdirs"
    );

    // Restore `families/` as a directory and put a regular file at `families/7`:
    // `dir.try_exists()` is Ok(true), then `count_dir_files(&dir)` must fail closed on `d`/`i`.
    fs::remove_file(&families_dir).unwrap();
    fs::create_dir_all(&families_dir).unwrap();
    fs::write(arena.family_dir(fid), b"not a family dir").unwrap();
    assert!(
        matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(_))),
        "delete_family_prefix must fail closed when count_dir_files hits ENOTDIR"
    );
}

#[cfg(unix)]
#[test]
fn family_arena_exists_checks_fail_closed_on_eacces() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePerms(PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    let tmp = TestTempDir::new("arena-eacces");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
    let fid = FamilyId(9);
    let families_dir = arena.family_dir(fid).parent().unwrap().to_path_buf();
    fs::create_dir_all(&families_dir).unwrap();

    let _restore = RestorePerms(families_dir.clone());
    fs::set_permissions(&families_dir, fs::Permissions::from_mode(0o000)).unwrap();

    // Skip assertion if running as root (CAP_DAC_OVERRIDE bypasses 0o000).
    if fs::metadata(arena.family_dir(fid))
        .err()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    {
        assert!(
            matches!(arena.family_usage(fid), Err(BlobError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "family_usage must propagate EACCES"
        );
        assert!(
            matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "delete_family_prefix must propagate EACCES"
        );
    }
}

#[test]
fn extent_tree_writer_is_window_size_invariant_and_handles_sparse_and_empty() {
    let tmp = TestTempDir::new("stream-writer");
    let store_a = LocalDirStore::open(tmp.path().join("a")).unwrap();
    let store_b = LocalDirStore::open(tmp.path().join("b")).unwrap();
    let store_c = LocalDirStore::open(tmp.path().join("c")).unwrap();

    let total = 3 * EXTENT_LEAF_SPAN as usize; // 1.5 MiB (height 1)
    let mut img = vec![0u8; total];
    // Data at [0..16K), zero hole inside data at [16K..24K), data at [24K..40K),
    // gap to [512K+4K..512K+64K), and non-zero last page.
    for (i, b) in img[0..16 * 1024].iter_mut().enumerate() {
        *b = ((i * 7 + 1) & 0xff).max(1) as u8;
    }
    for (i, b) in img[24 * 1024..40 * 1024].iter_mut().enumerate() {
        *b = ((i * 13 + 3) & 0xff).max(1) as u8;
    }
    for (i, b) in img[512 * 1024 + 4096..512 * 1024 + 64 * 1024]
        .iter_mut()
        .enumerate()
    {
        *b = ((i * 17 + 5) & 0xff).max(1) as u8;
    }
    img[total - 4096..].fill(0xab);

    let blob_cap = 32 * 1024; // 32 KiB cap forces multiple blobs across runs

    // Write in 12 KiB windows.
    let mut wa = ExtentTree::writer(&store_a, total as u64, blob_cap).unwrap();
    for (idx, chunk) in img.chunks(12 * 1024).enumerate() {
        wa.write_range((idx * 12 * 1024) as u64, chunk).unwrap();
    }
    let (tree_a, stats_a) = wa.finish().unwrap();

    // Write in 64 KiB windows.
    let mut wb = ExtentTree::writer(&store_b, total as u64, blob_cap).unwrap();
    for (idx, chunk) in img.chunks(64 * 1024).enumerate() {
        wb.write_range((idx * 64 * 1024) as u64, chunk).unwrap();
    }
    let (tree_b, stats_b) = wb.finish().unwrap();

    // Write only the non-zero ranges (simulating SEEK_DATA/SEEK_HOLE skipping).
    let mut wc = ExtentTree::writer(&store_c, total as u64, blob_cap).unwrap();
    wc.write_range(0, &img[0..40 * 1024]).unwrap();
    wc.write_range(
        512 * 1024 + 4096,
        &img[512 * 1024 + 4096..512 * 1024 + 64 * 1024],
    )
    .unwrap();
    wc.write_range((total - 4096) as u64, &img[total - 4096..])
        .unwrap();
    let (tree_c, stats_c) = wc.finish().unwrap();

    assert_eq!(tree_a.root_blob(), tree_b.root_blob());
    assert_eq!(tree_a.root_blob(), tree_c.root_blob());
    assert_eq!(tree_a, tree_b);
    assert_eq!(tree_a, tree_c);
    assert_eq!(stats_a, stats_b);
    assert_eq!(stats_a, stats_c);
    assert_eq!(tree_a.read_bytes(&store_a, 0, total).unwrap(), img);

    // Reload from root and verify exact bytes.
    let reloaded = ExtentTree::load(&store_a, tree_a.root_blob(), total as u64).unwrap();
    assert_eq!(reloaded.read_bytes(&store_a, 0, total).unwrap(), img);

    // All-zero non-empty and zero-length trees store zero data blobs.
    let store_z = LocalDirStore::open(tmp.path().join("z")).unwrap();
    let (zero_tree, zero_stats) = ExtentTree::writer(&store_z, 1024 * 1024, blob_cap)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(zero_stats.data_blobs_written, 0);
    assert_eq!(zero_stats.data_bytes_written, 0);
    assert!(store_z.list(Some(BlobClass::Data)).unwrap().is_empty());
    assert_eq!(
        zero_tree.read_bytes(&store_z, 0, 1024 * 1024).unwrap(),
        vec![0u8; 1024 * 1024]
    );

    let (empty_tree, empty_stats) = ExtentTree::writer(&store_z, 0, blob_cap)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(empty_tree.total_size(), 0);
    assert_eq!(empty_stats.data_blobs_written, 0);

    // Reject unaligned total_size, out-of-order range, and OOB range (each write_range error
    // poisons the writer, so test each refusal on a fresh writer and confirm poisoning).
    assert!(ExtentTree::writer(&store_z, 4097, blob_cap).is_err());

    let mut w_order = ExtentTree::writer(&store_z, 16 * 1024, blob_cap).unwrap();
    w_order.write_range(4096, &[1u8; 4096]).unwrap();
    let err = w_order
        .write_range(0, &[1u8; 4096])
        .expect_err("descending range must fail");
    assert!(matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")));
    assert!(
        w_order
            .write_range(8192, &[1u8; 4096])
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );
    assert!(
        w_order
            .finish()
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );

    let mut w_oob = ExtentTree::writer(&store_z, 16 * 1024, blob_cap).unwrap();
    assert!(matches!(
        w_oob.write_range(16 * 1024, &[1u8; 4096]),
        Err(BlobError::OutOfBounds { .. })
    ));
    assert!(w_oob.finish().unwrap_err().to_string().contains("poisoned"));

    // Verify crate-root re-exports exist beside ExtentTree.
    let _root_writer: crate::ExtentTreeWriter<'_, LocalDirStore> =
        crate::ExtentTree::writer(&store_z, 0, blob_cap).unwrap();
    let _root_delta: crate::ExtentDeltaWriter<'_, LocalDirStore> =
        empty_tree.delta_writer(&store_z, blob_cap).unwrap();
}

#[test]
fn extent_delta_writer_shares_untouched_subtrees_and_handles_zeroing() {
    let tmp = TestTempDir::new("delta-writer");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB (2 leaf buckets)
    let mut base_img = vec![0u8; total];
    base_img[0..8192].fill(0x11);
    base_img[EXTENT_LEAF_SPAN as usize..EXTENT_LEAF_SPAN as usize + 8192].fill(0x22);

    let mut bw = ExtentTree::writer(&store, total as u64, 32 * 1024).unwrap();
    bw.write_range(0, &base_img).unwrap();
    let (base_tree, _) = bw.finish().unwrap();

    // No writes -> exact same root, zero bytes written.
    let (same_tree, same_stats) = base_tree
        .delta_writer(&store, 32 * 1024)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(same_tree.root_blob(), base_tree.root_blob());
    assert_eq!(same_stats.total_bytes_written(), 0);
    assert_eq!(same_stats.subtrees_reused, base_tree.leaf_count());

    // Zeroing an already-zero page -> exact same root, zero bytes written.
    let mut zw = base_tree.delta_writer(&store, 32 * 1024).unwrap();
    zw.write_range(16 * 1024, &[0u8; 4096]).unwrap();
    let (z_tree, z_stats) = zw.finish().unwrap();
    assert_eq!(z_tree.root_blob(), base_tree.root_blob());
    assert_eq!(z_stats.total_bytes_written(), 0);

    // Overwrite page 0 with zeros and write page 2 with new data; bucket 1 is untouched.
    let mut dw = base_tree.delta_writer(&store, 32 * 1024).unwrap();
    dw.write_range(0, &[0u8; 4096]).unwrap();
    dw.write_range(8192, &[0x99u8; 4096]).unwrap();
    let (delta_tree, delta_stats) = dw.finish().unwrap();

    assert_eq!(delta_stats.data_blobs_written, 1);
    assert_eq!(delta_stats.data_bytes_written, 4096);
    assert_eq!(delta_stats.subtrees_reused, 1);

    let mut expected = base_img.clone();
    expected[0..4096].fill(0);
    expected[8192..12 * 1024].fill(0x99);
    assert_eq!(delta_tree.read_bytes(&store, 0, total).unwrap(), expected);
}

struct FailOncePutDataStore<S> {
    inner: S,
    fail_on_data_put: usize,
    data_put_attempts: std::sync::atomic::AtomicUsize,
    index_put_attempts: std::sync::atomic::AtomicUsize,
    total_put_attempts: std::sync::atomic::AtomicUsize,
}

impl<S> FailOncePutDataStore<S> {
    fn new(inner: S, fail_on_data_put: usize) -> Self {
        Self {
            inner,
            fail_on_data_put,
            data_put_attempts: std::sync::atomic::AtomicUsize::new(0),
            index_put_attempts: std::sync::atomic::AtomicUsize::new(0),
            total_put_attempts: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn total_puts(&self) -> usize {
        self.total_put_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn index_puts(&self) -> usize {
        self.index_put_attempts
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl<S: BlobStore> BlobStore for FailOncePutDataStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.total_put_attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match id.tag.class() {
            BlobClass::Data => {
                let n = self
                    .data_put_attempts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if n == self.fail_on_data_put {
                    return Err(BlobError::Io(std::io::Error::other(
                        "injected mid-stream put_data failure",
                    )));
                }
            }
            BlobClass::Index => {
                self.index_put_attempts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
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
}

#[test]
fn streaming_writers_poison_after_mid_stream_put_data_error() {
    let tmp = TestTempDir::new("stream-poison");
    let blob_cap = 16 * 1024; // 4 pages per data blob
    let total = 64 * 1024u64;
    let chunk_a = vec![0x11u8; blob_cap];
    let chunk_b = vec![0x22u8; blob_cap];
    let chunk_c = vec![0x33u8; blob_cap];

    // 1. ExtentTreeWriter: fail once on the 2nd put_data call.
    let store_full =
        FailOncePutDataStore::new(LocalDirStore::open(tmp.path().join("full")).unwrap(), 2);
    let mut w = ExtentTree::writer(&store_full, total, blob_cap).unwrap();
    w.write_range(0, &chunk_a).expect("1st blob must succeed");
    assert_eq!(store_full.total_puts(), 1);

    let err = w
        .write_range(blob_cap as u64, &chunk_b)
        .expect_err("2nd blob must return injected store error");
    assert!(
        matches!(err, BlobError::Io(ref io_err) if io_err.to_string().contains("injected mid-stream put_data failure")),
        "expected store error, got {err:?}"
    );
    let puts_after_fail = store_full.total_puts();
    assert_eq!(puts_after_fail, 2);

    // Retry of the exact same range must fail closed without putting anything more.
    let retry_err = w
        .write_range(blob_cap as u64, &chunk_b)
        .expect_err("retry after error must fail closed");
    assert!(
        retry_err.to_string().contains("poisoned"),
        "expected poisoned error on retry, got {retry_err}"
    );
    assert_eq!(store_full.total_puts(), puts_after_fail);

    // Subsequent range must also fail closed.
    let next_err = w
        .write_range((2 * blob_cap) as u64, &chunk_c)
        .expect_err("later write_range must fail closed");
    assert!(
        next_err.to_string().contains("poisoned"),
        "expected poisoned error on later range, got {next_err}"
    );
    assert_eq!(store_full.total_puts(), puts_after_fail);

    // finish() must fail closed, produce no tree, and write no index or data blobs.
    let fin_err = w
        .finish()
        .expect_err("finish after error must fail closed and produce no tree");
    assert!(
        fin_err.to_string().contains("poisoned"),
        "expected poisoned error on finish, got {fin_err}"
    );
    assert_eq!(store_full.total_puts(), puts_after_fail);
    assert_eq!(store_full.index_puts(), 0);

    // 2. ExtentDeltaWriter: fail once on the 2nd put_data call.
    let base_store = LocalDirStore::open(tmp.path().join("delta")).unwrap();
    let (base_tree, _) =
        ExtentTree::write_full(&base_store, &vec![0x01u8; total as usize], blob_cap, &[]).unwrap();

    let store_delta = FailOncePutDataStore::new(base_store, 2);
    let mut dw = base_tree.delta_writer(&store_delta, blob_cap).unwrap();
    dw.write_range(0, &chunk_a)
        .expect("1st delta blob must succeed");
    assert_eq!(store_delta.total_puts(), 1);

    let err = dw
        .write_range(blob_cap as u64, &chunk_b)
        .expect_err("2nd delta blob must return injected store error");
    assert!(
        matches!(err, BlobError::Io(ref io_err) if io_err.to_string().contains("injected mid-stream put_data failure")),
        "expected store error, got {err:?}"
    );
    let delta_puts_after_fail = store_delta.total_puts();
    assert_eq!(delta_puts_after_fail, 2);

    let retry_err = dw
        .write_range(blob_cap as u64, &chunk_b)
        .expect_err("delta retry after error must fail closed");
    assert!(
        retry_err.to_string().contains("poisoned"),
        "expected poisoned error on delta retry, got {retry_err}"
    );
    assert_eq!(store_delta.total_puts(), delta_puts_after_fail);

    let fin_err = dw
        .finish()
        .expect_err("delta finish after error must fail closed and produce no tree");
    assert!(
        fin_err.to_string().contains("poisoned"),
        "expected poisoned error on delta finish, got {fin_err}"
    );
    assert_eq!(store_delta.total_puts(), delta_puts_after_fail);
    assert_eq!(store_delta.index_puts(), 0);
}

#[test]
fn extent_tree_writer_matches_write_full_bytes_for_dense_sparse_and_all_zero() {
    let tmp = TestTempDir::new("stream-vs-full");
    let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB
    let blob_cap = 64 * 1024;

    // 1. Dense image (every page non-zero).
    let mut dense = vec![0u8; total];
    for (i, b) in dense.iter_mut().enumerate() {
        *b = (((i.wrapping_mul(31)) ^ (i >> 8)) as u8).max(1);
    }
    let store_full_d = LocalDirStore::open(tmp.path().join("full-dense")).unwrap();
    let store_stream_d = LocalDirStore::open(tmp.path().join("stream-dense")).unwrap();
    let (full_d, _) = ExtentTree::write_full(&store_full_d, &dense, blob_cap, &[]).unwrap();
    let mut w_d = ExtentTree::writer(&store_stream_d, total as u64, blob_cap).unwrap();
    for (idx, chunk) in dense.chunks(20 * 1024).enumerate() {
        w_d.write_range((idx * 20 * 1024) as u64, chunk).unwrap();
    }
    let (stream_d, _) = w_d.finish().unwrap();
    assert_eq!(
        stream_d.read_bytes(&store_stream_d, 0, total).unwrap(),
        dense
    );
    assert_eq!(
        stream_d.read_bytes(&store_stream_d, 0, total).unwrap(),
        full_d.read_bytes(&store_full_d, 0, total).unwrap()
    );

    // 2. Sparse image (non-zero segments separated by zero holes across blob_cap & leaf spans).
    let mut sparse = vec![0u8; total];
    for (i, b) in sparse[0..24 * 1024].iter_mut().enumerate() {
        *b = ((i * 7 + 3) as u8).max(1);
    }
    for (i, b) in sparse[40 * 1024..96 * 1024].iter_mut().enumerate() {
        *b = ((i * 11 + 5) as u8).max(1);
    }
    for (i, b) in sparse[EXTENT_LEAF_SPAN as usize + 8192..EXTENT_LEAF_SPAN as usize + 80 * 1024]
        .iter_mut()
        .enumerate()
    {
        *b = ((i * 17 + 9) as u8).max(1);
    }
    sparse[total - 4096..].fill(0xcd);

    let store_full_s = LocalDirStore::open(tmp.path().join("full-sparse")).unwrap();
    let store_stream_s = LocalDirStore::open(tmp.path().join("stream-sparse")).unwrap();
    let (full_s, _) = ExtentTree::write_full(&store_full_s, &sparse, blob_cap, &[]).unwrap();
    let mut w_s = ExtentTree::writer(&store_stream_s, total as u64, blob_cap).unwrap();
    for (idx, chunk) in sparse.chunks(28 * 1024).enumerate() {
        w_s.write_range((idx * 28 * 1024) as u64, chunk).unwrap();
    }
    let (stream_s, _) = w_s.finish().unwrap();

    // Roots are intentionally not compared for sparse images: `ExtentTree::write_full` cuts
    // non-zero segments at fixed `blob_cap` guest-offset boundaries and emits separate blobs
    // around zero gaps, whereas `ExtentTreeWriter` packs non-zero pages contiguously across
    // holes and `blob_cap` guest-offset boundaries into exact `blob_cap`-byte blobs.
    assert_ne!(stream_s.root_blob(), full_s.root_blob());
    assert_eq!(
        stream_s.read_bytes(&store_stream_s, 0, total).unwrap(),
        sparse
    );
    assert_eq!(
        stream_s.read_bytes(&store_stream_s, 0, total).unwrap(),
        full_s.read_bytes(&store_full_s, 0, total).unwrap()
    );

    // 3. All-zero image.
    let zeros = vec![0u8; total];
    let store_full_z = LocalDirStore::open(tmp.path().join("full-zero")).unwrap();
    let store_stream_z = LocalDirStore::open(tmp.path().join("stream-zero")).unwrap();
    let (full_z, _) = ExtentTree::write_full(&store_full_z, &zeros, blob_cap, &[]).unwrap();
    let mut w_z = ExtentTree::writer(&store_stream_z, total as u64, blob_cap).unwrap();
    w_z.write_range(0, &zeros).unwrap();
    let (stream_z, _) = w_z.finish().unwrap();
    assert_eq!(
        stream_z.read_bytes(&store_stream_z, 0, total).unwrap(),
        zeros
    );
    assert_eq!(
        stream_z.read_bytes(&store_stream_z, 0, total).unwrap(),
        full_z.read_bytes(&store_full_z, 0, total).unwrap()
    );
    assert_eq!(stream_z.root_blob(), full_z.root_blob());
}

#[test]
fn extent_delta_writer_matches_write_delta_bytes() {
    let tmp = TestTempDir::new("stream-vs-delta");
    let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB
    let blob_cap = 32 * 1024;

    let mut base = vec![0u8; total];
    for (i, b) in base[0..64 * 1024].iter_mut().enumerate() {
        *b = ((i * 5 + 1) as u8).max(1);
    }
    for (i, b) in base[EXTENT_LEAF_SPAN as usize - 8192..EXTENT_LEAF_SPAN as usize + 32 * 1024]
        .iter_mut()
        .enumerate()
    {
        *b = ((i * 13 + 7) as u8).max(1);
    }

    let store_batch = LocalDirStore::open(tmp.path().join("batch")).unwrap();
    let store_stream = LocalDirStore::open(tmp.path().join("stream")).unwrap();
    let (base_batch, _) = ExtentTree::write_full(&store_batch, &base, blob_cap, &[]).unwrap();
    let (base_stream, _) = ExtentTree::write_full(&store_stream, &base, blob_cap, &[]).unwrap();

    // Dirty ranges: overwrite + zeroing + crossing the leaf boundary + writing into a hole.
    let d1 = vec![0x42u8; 8192]; // [4096..12288)
    let d2 = vec![0u8; 8192]; // [16384..24576) zeroing existing data
    let mut d3 = vec![0x77u8; 16 * 1024]; // [512K - 4K .. 512K + 12K) crossing leaf boundary
    d3[4096..8192].fill(0); // interior zero page
    let d4 = vec![0x99u8; 12 * 1024]; // [768K .. 780K) into previously zero region

    let dirty: &[(u64, &[u8])] = &[
        (4096, &d1),
        (16 * 1024, &d2),
        (EXTENT_LEAF_SPAN - 4096, &d3),
        (768 * 1024, &d4),
    ];

    let (delta_batch, _) = base_batch
        .write_delta(&store_batch, dirty, None, blob_cap)
        .unwrap();
    let mut dw = base_stream.delta_writer(&store_stream, blob_cap).unwrap();
    for &(off, bytes) in dirty {
        dw.write_range(off, bytes).unwrap();
    }
    let (delta_stream, _) = dw.finish().unwrap();

    let mut expected = base.clone();
    for &(off, bytes) in dirty {
        expected[off as usize..off as usize + bytes.len()].copy_from_slice(bytes);
    }
    assert_eq!(
        delta_stream.read_bytes(&store_stream, 0, total).unwrap(),
        expected
    );
    assert_eq!(
        delta_stream.read_bytes(&store_stream, 0, total).unwrap(),
        delta_batch.read_bytes(&store_batch, 0, total).unwrap()
    );
}

#[test]
fn extent_delta_writer_reuses_untouched_leaf_and_internal_nodes_across_boundaries() {
    let tmp = TestTempDir::new("delta-boundaries");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let fanout = EXTENT_INTERNAL_FANOUT as u64;
    let internal_span = fanout * EXTENT_LEAF_SPAN; // 32 MiB per level-1 internal node
    let total = 3 * internal_span; // 96 MiB -> height 2 (3 level-1 internals under 1 root)
    let blob_cap = 32 * 1024;

    // Populate buckets across all 3 level-1 internal subtrees:
    // - internal (1, 0): buckets 0, 10, 11, 62, 63
    // - internal (1, 64): buckets 64, 65, 100
    // - internal (1, 128): buckets 128, 150
    let populated_buckets: &[u64] = &[0, 10, 11, 62, 63, 64, 65, 100, 128, 150];
    let mut bw = ExtentTree::writer(&store, total, blob_cap).unwrap();
    for &b in populated_buckets {
        let page = vec![(b as u8).wrapping_add(1); EXTENT_PAGE_SIZE as usize];
        bw.write_range(b * EXTENT_LEAF_SPAN, &page).unwrap();
    }
    let (base_tree, _) = bw.finish().unwrap();
    assert_eq!(base_tree.height(), 2);
    assert_eq!(base_tree.leaves.len(), populated_buckets.len());
    assert!(base_tree.internals.contains_key(&(1, 0)));
    assert!(base_tree.internals.contains_key(&(1, fanout)));
    assert!(base_tree.internals.contains_key(&(1, 2 * fanout)));
    assert!(base_tree.internals.contains_key(&(2, 0)));

    // Delta touching:
    // 1. Leaf boundary between bucket 10 and bucket 11 (within internal (1, 0)).
    // 2. Internal-node boundary between bucket 63 (last of internal (1, 0)) and bucket 64
    //    (first of internal (1, 64)).
    let leaf_cross_off = 11 * EXTENT_LEAF_SPAN - EXTENT_PAGE_SIZE;
    let leaf_cross_data = vec![0xaau8; (2 * EXTENT_PAGE_SIZE) as usize];
    let internal_cross_off = internal_span - EXTENT_PAGE_SIZE;
    let internal_cross_data = vec![0xbbu8; (2 * EXTENT_PAGE_SIZE) as usize];

    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    dw.write_range(leaf_cross_off, &leaf_cross_data).unwrap();
    dw.write_range(internal_cross_off, &internal_cross_data)
        .unwrap();
    let (delta_tree, stats) = dw.finish().unwrap();

    let touched_buckets: &[u64] = &[10, 11, 63, 64];
    assert_eq!(
        stats.subtrees_reused,
        populated_buckets.len() - touched_buckets.len()
    );

    // Reload from persisted root to verify the actual stored tree nodes match in-memory state.
    let reloaded = ExtentTree::load(&store, delta_tree.root_blob(), total).unwrap();
    assert_eq!(reloaded.leaves, delta_tree.leaves);
    assert_eq!(reloaded.internals, delta_tree.internals);

    // Every untouched leaf keeps the exact base BlobId; every touched leaf has a new BlobId.
    for &b in populated_buckets {
        let base_id = base_tree.leaves[&b].0;
        let delta_id = reloaded.leaves[&b].0;
        if touched_buckets.contains(&b) {
            assert_ne!(delta_id, base_id, "touched leaf bucket {b} must be new");
        } else {
            assert_eq!(
                delta_id, base_id,
                "untouched leaf bucket {b} must reuse base BlobId"
            );
        }
    }

    // Internal nodes: (1, 0), (1, 64), and root (2, 0) are new; (1, 128) is reused by BlobId.
    assert_ne!(
        reloaded.internals[&(1, 0)],
        base_tree.internals[&(1, 0)],
        "touched internal (1, 0) must be new"
    );
    assert_ne!(
        reloaded.internals[&(1, fanout)],
        base_tree.internals[&(1, fanout)],
        "touched internal (1, 64) must be new"
    );
    assert_eq!(
        reloaded.internals[&(1, 2 * fanout)],
        base_tree.internals[&(1, 2 * fanout)],
        "untouched internal (1, 128) must reuse base BlobId"
    );
    assert_ne!(
        reloaded.internals[&(2, 0)],
        base_tree.internals[&(2, 0)],
        "root internal (2, 0) must be new"
    );

    // Verify bytes at the boundary crossings and at an untouched subtree.
    assert_eq!(
        reloaded
            .read_bytes(&store, leaf_cross_off, leaf_cross_data.len())
            .unwrap(),
        leaf_cross_data
    );
    assert_eq!(
        reloaded
            .read_bytes(&store, internal_cross_off, internal_cross_data.len())
            .unwrap(),
        internal_cross_data
    );
    assert_eq!(
        reloaded
            .read_bytes(&store, 128 * EXTENT_LEAF_SPAN, EXTENT_PAGE_SIZE as usize)
            .unwrap(),
        vec![129u8; EXTENT_PAGE_SIZE as usize]
    );
}

#[test]
fn extent_delta_writer_rejects_overlapping_descending_unaligned_and_oob_ranges() {
    let tmp = TestTempDir::new("delta-reject");
    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let total = 32 * 1024u64;
    let blob_cap = 16 * 1024;
    let (base_tree, _) = ExtentTree::writer(&store, total, blob_cap)
        .unwrap()
        .finish()
        .unwrap();

    // Overlapping range: [4096..12288) followed by [8192..16384).
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    dw.write_range(4096, &[1u8; 8192]).unwrap();
    let err = dw
        .write_range(8192, &[2u8; 8192])
        .expect_err("overlapping range must be refused");
    assert!(
        matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")),
        "expected overlapping precedes-cursor error, got {err:?}"
    );
    assert!(
        dw.write_range(12288, &[3u8; 4096])
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );
    assert!(dw.finish().unwrap_err().to_string().contains("poisoned"));

    // Descending range: [8192..12288) followed by [0..4096).
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    dw.write_range(8192, &[1u8; 4096]).unwrap();
    let err = dw
        .write_range(0, &[2u8; 4096])
        .expect_err("descending range must be refused");
    assert!(
        matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")),
        "expected descending precedes-cursor error, got {err:?}"
    );

    // Unaligned guest_offset.
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    let err = dw
        .write_range(512, &[1u8; 4096])
        .expect_err("unaligned offset must be refused");
    assert!(
        matches!(err, BlobError::InvalidFormat(ref m) if m.contains("page aligned")),
        "expected page-aligned error for offset, got {err:?}"
    );

    // Unaligned data length.
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    let err = dw
        .write_range(0, &[1u8; 512])
        .expect_err("unaligned length must be refused");
    assert!(
        matches!(err, BlobError::InvalidFormat(ref m) if m.contains("page aligned")),
        "expected page-aligned error for len, got {err:?}"
    );

    // Out-of-range end > total_size.
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    let err = dw
        .write_range(total - 4096, &[1u8; 8192])
        .expect_err("out-of-range write must be refused");
    assert!(
        matches!(
            err,
            BlobError::OutOfBounds {
                offset,
                len: 8192,
                total: t
            } if offset == total - 4096 && t == total
        ),
        "expected OutOfBounds, got {err:?}"
    );

    // Overflowing guest_offset + len.
    let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
    let err = dw
        .write_range(u64::MAX - 4095, &[1u8; 4096])
        .expect_err("overflowing range must be refused");
    assert!(
        matches!(err, BlobError::OutOfBounds { .. }),
        "expected OutOfBounds on overflow, got {err:?}"
    );
}
