#![forbid(unsafe_code)]

//! [`LazyJobDisk`]: a job disk whose base is read on first touch, against a local store, against
//! [`JobDisk`] as the reference, and through a real [`PagerDaemon`].

#[path = "support/counting_store.rs"]
mod counting_store;
use counting_store::{CountingStore, Reads};

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, DEFAULT_LEAF_SIZE, EXTENT_PAGE_SIZE, ExtentSource, ExtentTree,
    LeafManifest, LocalDirStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    BaseDiskCache, BlobRangeSource, DiskTreeWriteOptions, JobDisk, LazyJobDisk, PagerBlobStore,
    PagerClient, PagerConfig, PagerDaemon, PagerError, ResolvedRange, SPAN_CACHE_BLOBS,
    SandboxRegistration, write_disk_tree,
};

const PAGE: u64 = EXTENT_PAGE_SIZE;
const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-lazy-disk-{label}-{pid}-{seq}"));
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

/// A deterministic stream of 64-bit values.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 16
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// Bytes that are never zero, so a page of them is never taken for a hole.
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() % 255) as u8 + 1).collect()
    }
}

/// What a test may make the source do.
#[derive(Default)]
struct Switches {
    resolves: AtomicU64,
    fail: AtomicBool,
    /// Report only the first page of the blob as present.
    narrow: AtomicBool,
    /// When not zero: report as present only the units of this size that hold the request.
    unit: AtomicU64,
}

/// A source that opens blobs in a local store.
struct StoreSource {
    store: Arc<LocalDirStore>,
    switches: Arc<Switches>,
}

impl BlobRangeSource for StoreSource {
    fn query_present(
        &mut self,
        _blob_id: BlobId,
        _offset: u64,
        _len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        Ok(None)
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        self.switches.resolves.fetch_add(1, Ordering::Relaxed);
        if self.switches.fail.load(Ordering::Relaxed) {
            return Err(PagerError::Io(io::Error::other("injected resolve failure")));
        }
        let file = File::open(self.store.blob_path(&blob_id)?)?;
        let total_len = file.metadata()?.len();
        let unit = self.switches.unit.load(Ordering::Relaxed);
        let (present_offset, present_end) = if self.switches.narrow.load(Ordering::Relaxed) {
            (0, PAGE)
        } else if let Some(index) = offset.checked_div(unit) {
            (index * unit, (offset + len).div_ceil(unit) * unit)
        } else {
            (0, total_len)
        };
        Ok(ResolvedRange {
            file,
            present_offset,
            present_len: present_end.min(total_len) - present_offset,
            total_len,
        })
    }
}

/// A base disk in a local store, with the image file it was made from.
struct Base {
    store: Arc<LocalDirStore>,
    image: File,
    bytes: Vec<u8>,
    tree: ExtentTree,
    switches: Arc<Switches>,
}

impl Base {
    /// A disk of `len` bytes holding `data` regions of `(offset, len)`; the rest is holes.
    fn new(tmp: &TempDir, len: u64, data: &[(u64, u64)], blob_cap: usize) -> Self {
        let store = Arc::new(LocalDirStore::open(tmp.path().join("store")).expect("open store"));
        let image = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(tmp.path().join("base.img"))
            .expect("create image");
        image.set_len(len).expect("set_len");
        let mut bytes = vec![0u8; len as usize];
        let mut rng = Rng(0x00C0_FFEE);
        for &(offset, region_len) in data {
            let region = rng.bytes(region_len as usize);
            image.write_all_at(&region, offset).expect("write region");
            bytes[offset as usize..(offset + region_len) as usize].copy_from_slice(&region);
        }
        let options = DiskTreeWriteOptions {
            blob_cap,
            window_bytes: MIB as usize,
        };
        let (tree, _) = write_disk_tree(store.as_ref(), &image, options).expect("disk tree");
        Self {
            store,
            image,
            bytes,
            tree,
            switches: Arc::new(Switches::default()),
        }
    }

    /// 8 MiB: data at the start, a hole, data across the 4 MiB mark, a hole, a last page.
    fn patterned(tmp: &TempDir) -> Self {
        Self::new(
            tmp,
            8 * MIB,
            &[
                (0, 300 * KIB),
                (4 * MIB - 64 * KIB, 200 * KIB),
                (8 * MIB - PAGE, PAGE),
            ],
            256 * KIB as usize,
        )
    }

    fn lazy(&self, path: PathBuf) -> LazyJobDisk<StoreSource> {
        let source = StoreSource {
            store: Arc::clone(&self.store),
            switches: Arc::clone(&self.switches),
        };
        LazyJobDisk::create(self.tree.clone(), source, path).expect("create lazy disk")
    }

    fn resolves(&self) -> u64 {
        self.switches.resolves.load(Ordering::Relaxed)
    }
}

fn read<S: BlobRangeSource>(disk: &LazyJobDisk<S>, offset: u64, len: u64) -> Vec<u8> {
    let mut buf = vec![0xEE; len as usize];
    disk.read_at(offset, &mut buf).expect("read_at");
    buf
}

fn allocated_bytes(path: &Path) -> u64 {
    fs::metadata(path).expect("stat").blocks() * 512
}

#[test]
fn lazy_disk_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LazyJobDisk<StoreSource>>();
    assert_send_sync::<LazyJobDisk<PagerClient>>();
}

#[test]
fn reads_before_any_write_are_the_base_and_resolve_only_the_blobs_they_touch() {
    let tmp = TempDir::new("reads");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));
    assert_eq!(disk.len(), 8 * MIB);
    assert_eq!(base.resolves(), 0, "creating the disk reads nothing");
    assert_eq!(allocated_bytes(disk.path()), 0);

    // Inside a hole: zeros, and nothing asked of the source.
    assert!(read(&disk, MIB + 123, 70 * KIB).iter().all(|&b| b == 0));
    assert_eq!(base.resolves(), 0);

    // One page of the first region.
    assert_eq!(
        read(&disk, 8 * KIB, PAGE),
        base.bytes[8 * KIB as usize..12 * KIB as usize]
    );
    assert_eq!(base.resolves(), 1);
    assert_eq!(disk.stats().base_bytes_touched, PAGE);

    // Unaligned, from the end of the first region across the hole's start.
    let (at, len) = (300 * KIB - 5000, 9000);
    assert_eq!(
        read(&disk, at, len),
        base.bytes[at as usize..(at + len) as usize]
    );
    // Unaligned, from the hole across the second region and out again.
    let (at, len) = (4 * MIB - 64 * KIB - 777, 200 * KIB + 2000);
    assert_eq!(
        read(&disk, at, len),
        base.bytes[at as usize..(at + len) as usize]
    );

    assert!(read(&disk, 0, 8 * MIB) == base.bytes);
    let stats = disk.stats();
    assert_eq!(stats.base_bytes_touched, 300 * KIB + 200 * KIB + PAGE);
    assert_eq!(stats.upper_bytes_read, 0);
    assert_eq!(stats.base_resolves, base.resolves());
    assert_eq!(disk.dirty_page_count(), 0);
    assert_eq!(
        allocated_bytes(disk.path()),
        0,
        "a read writes nothing to the upper"
    );
}

#[test]
fn a_write_of_whole_pages_copies_nothing_and_a_partial_first_write_copies_one_page() {
    let tmp = TempDir::new("copy-up");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));
    let mut model = base.bytes.clone();
    let mut rng = Rng(7);
    let mut write = |offset: u64, len: u64| {
        let data = rng.bytes(len as usize);
        disk.write_at(offset, &data).expect("write_at");
        model[offset as usize..(offset + len) as usize].copy_from_slice(&data);
    };

    // Two whole pages over base data: nothing is read from the base.
    write(16 * KIB, 2 * PAGE);
    assert_eq!(disk.stats().pages_copied_up, 0);
    assert_eq!(base.resolves(), 0);
    assert_eq!(disk.dirty_page_count(), 2);

    // Ten bytes inside a page of base data: that page is copied, once.
    write(100 * KIB + 50, 10);
    assert_eq!(disk.stats().pages_copied_up, 1);
    write(100 * KIB + 2000, 10);
    assert_eq!(disk.stats().pages_copied_up, 1);
    assert_eq!(disk.dirty_page_count(), 3);

    // Ten bytes from the first byte of a page: the rest of that page is the base's.
    write(120 * KIB, 10);
    assert_eq!(disk.stats().pages_copied_up, 2);

    // From the middle of one page to the middle of the page after the next: both ends are
    // copied, the page between them is not.
    write(200 * KIB + 100, 2 * PAGE);
    assert_eq!(disk.stats().pages_copied_up, 4);
    assert_eq!(disk.dirty_page_count(), 7);

    // The same again starts in a page already written and ends in one already written.
    write(200 * KIB + 100, 2 * PAGE);
    assert_eq!(disk.stats().pages_copied_up, 4);

    // A short write inside a hole.
    write(2 * MIB + 1, 3);
    assert_eq!(disk.stats().pages_copied_up, 5);

    // The last byte of the disk.
    write(8 * MIB - 1, 1);
    assert_eq!(disk.stats().pages_copied_up, 6);

    assert!(read(&disk, 0, 8 * MIB) == model);
    // A read that starts in the base, crosses written pages and ends in the base.
    let (at, len) = (196 * KIB - 3, 20 * KIB);
    assert_eq!(
        read(&disk, at, len),
        model[at as usize..(at + len) as usize]
    );
    assert!(disk.stats().upper_bytes_read > 0);
    disk.flush().expect("flush");
}

#[test]
fn the_same_operations_on_a_copied_disk_and_a_lazy_disk_read_and_capture_the_same() {
    for seed in [1u64, 2, 3] {
        let tmp = TempDir::new("differential");
        let base = Base::patterned(&tmp);
        let lazy = base.lazy(tmp.path().join("lazy.upper"));
        let copied = JobDisk::create(&base.image, base.tree.clone(), tmp.path().join("copy.img"))
            .expect("create copied disk");
        let mut model = base.bytes.clone();
        let mut rng = Rng(seed);
        let disk_len = lazy.len();

        for step in 0..600 {
            // Half the operations are page-aligned, as a guest file system's are.
            let aligned = rng.below(2) == 0;
            let len = if aligned {
                (1 + rng.below(40)) * PAGE
            } else {
                1 + rng.below(70 * KIB)
            };
            // Cluster around the data regions so base data, holes and written pages all mix.
            let centre = [100 * KIB, 4 * MIB, 8 * MIB - 64 * KIB, 2 * MIB][rng.below(4) as usize];
            let mut offset = (centre + rng.below(400 * KIB)).saturating_sub(200 * KIB);
            if aligned {
                offset -= offset % PAGE;
            }
            let offset = offset.min(disk_len - len);

            if rng.below(3) == 0 {
                let data = rng.bytes(len as usize);
                lazy.write_at(offset, &data).expect("lazy write");
                copied.write_at(offset, &data).expect("copied write");
                model[offset as usize..(offset + len) as usize].copy_from_slice(&data);
            } else {
                let got = read(&lazy, offset, len);
                let mut want = vec![0u8; len as usize];
                copied.read_at(offset, &mut want).expect("copied read");
                assert!(
                    got == want,
                    "seed {seed} step {step}: read of {len} at {offset}"
                );
                assert!(got == model[offset as usize..(offset + len) as usize]);
            }
        }

        assert!(read(&lazy, 0, disk_len) == model, "seed {seed}");
        assert_eq!(lazy.dirty_page_count(), copied.dirty_page_count());
        let (lazy_tree, _) = lazy.capture(base.store.as_ref()).expect("lazy capture");
        let (copied_tree, _) = copied.capture(base.store.as_ref()).expect("copied capture");
        assert_eq!(
            lazy_tree.root_blob(),
            copied_tree.root_blob(),
            "seed {seed}"
        );
        let restored = lazy_tree
            .read_bytes(base.store.as_ref(), 0, disk_len as usize)
            .expect("read the captured tree");
        assert!(
            restored == model,
            "seed {seed}: the captured tree is the disk"
        );
    }
}

#[test]
fn a_capture_with_no_writes_is_the_base_and_reads_nothing() {
    let tmp = TempDir::new("capture-clean");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));
    let (tree, stats) = disk.capture(base.store.as_ref()).expect("capture");
    assert_eq!(tree.root_blob(), base.tree.root_blob());
    assert_eq!(stats.data_bytes_written, 0);
    assert_eq!(base.resolves(), 0);
}

#[test]
fn two_disks_over_one_base_do_not_see_each_others_writes_and_the_base_is_unchanged() {
    let tmp = TempDir::new("siblings");
    let base = Base::patterned(&tmp);
    let (a, b) = (
        base.lazy(tmp.path().join("a.upper")),
        base.lazy(tmp.path().join("b.upper")),
    );
    let mut rng = Rng(11);
    let data = rng.bytes(3 * PAGE as usize + 17);
    a.write_at(40 * KIB + 9, &data).expect("write a");

    assert!(read(&b, 0, 8 * MIB) == base.bytes);
    assert_eq!(b.dirty_page_count(), 0);
    let got = read(&a, 40 * KIB + 9, data.len() as u64);
    assert!(got == data);

    // A clone of `a`: a new disk over what `a` captured sees `a`'s writes and takes its own.
    let (a_tree, _) = a.capture(base.store.as_ref()).expect("capture a");
    let source = StoreSource {
        store: Arc::clone(&base.store),
        switches: Arc::clone(&base.switches),
    };
    let child = LazyJobDisk::create(a_tree, source, tmp.path().join("child.upper")).expect("child");
    assert!(read(&child, 0, 8 * MIB) == read(&a, 0, 8 * MIB));
    child.write_at(0, &[0xAB; 4096]).expect("write child");
    assert_eq!(read(&a, 0, PAGE), base.bytes[..PAGE as usize]);

    let again = base
        .tree
        .read_bytes(base.store.as_ref(), 0, 8 * MIB as usize)
        .expect("read the base tree");
    assert!(again == base.bytes, "the base tree is what it was");
}

#[test]
fn concurrent_first_writes_to_one_page_keep_every_writers_bytes() {
    const WRITERS: u64 = 8;
    const SECTOR: u64 = 512;
    const PAGES: u64 = 96;
    let tmp = TempDir::new("concurrent");
    let base = Base::new(&tmp, PAGES * PAGE, &[(0, PAGES * PAGE)], 256 * KIB as usize);
    let disk = base.lazy(tmp.path().join("job.upper"));

    // On every page at once: each writer its own 512-byte sector, all of them first writes.
    for page in 0..PAGES {
        let barrier = Barrier::new(WRITERS as usize);
        thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (disk, barrier) = (&disk, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let fill = [0x80 | writer as u8; SECTOR as usize];
                    disk.write_at(page * PAGE + writer * SECTOR, &fill)
                        .expect("write a sector");
                });
            }
        });
    }

    let got = read(&disk, 0, PAGES * PAGE);
    for page in 0..PAGES {
        for sector in 0..PAGE / SECTOR {
            let at = (page * PAGE + sector * SECTOR) as usize;
            let piece = &got[at..at + SECTOR as usize];
            if sector < WRITERS {
                assert!(
                    piece.iter().all(|&b| b == 0x80 | sector as u8),
                    "page {page}: writer {sector}'s sector was lost"
                );
            } else {
                assert!(
                    piece == &base.bytes[at..at + SECTOR as usize],
                    "page {page}"
                );
            }
        }
    }
    assert_eq!(
        disk.stats().pages_copied_up,
        PAGES,
        "each page is copied once"
    );
    assert_eq!(disk.dirty_page_count(), PAGES);
}

#[test]
fn a_failed_resolve_is_an_error_that_marks_nothing_and_the_disk_stays_usable() {
    let tmp = TempDir::new("resolve-fails");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));

    base.switches.fail.store(true, Ordering::Relaxed);
    let mut buf = [0u8; 4096];
    assert!(disk.read_at(0, &mut buf).is_err());
    // A partial first write has to read its page from the base.
    assert!(disk.write_at(10, &[1, 2, 3]).is_err());
    assert_eq!(disk.dirty_page_count(), 0);
    // A hole needs nothing from the source, and neither does a write of whole pages.
    assert!(read(&disk, MIB, PAGE).iter().all(|&b| b == 0));
    disk.write_at(8 * KIB, &[9; 4096]).expect("whole page");

    base.switches.fail.store(false, Ordering::Relaxed);
    assert_eq!(read(&disk, 0, 8 * KIB), base.bytes[..8 * KIB as usize]);
    assert_eq!(read(&disk, 8 * KIB, PAGE), [9; 4096]);
    disk.write_at(10, &[1, 2, 3]).expect("partial write");
    assert_eq!(read(&disk, 10, 3), [1, 2, 3]);
    assert_eq!(read(&disk, 13, 100), base.bytes[13..113]);
}

#[test]
fn a_resolved_span_that_does_not_cover_the_request_is_refused() {
    let tmp = TempDir::new("narrow");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));
    base.switches.narrow.store(true, Ordering::Relaxed);

    // The first page of the first blob is inside what the source reports.
    assert_eq!(read(&disk, 0, PAGE), base.bytes[..PAGE as usize]);
    let mut buf = [0u8; 4096];
    let err = disk
        .read_at(64 * KIB, &mut buf)
        .expect_err("outside the span");
    assert!(err.to_string().contains("resolve_range returned"), "{err}");

    base.switches.narrow.store(false, Ordering::Relaxed);
    assert_eq!(
        read(&disk, 64 * KIB, PAGE),
        base.bytes[64 * KIB as usize..68 * KIB as usize]
    );
}

#[test]
fn what_resolves_found_present_in_a_blobs_file_is_kept_until_the_file_changes() {
    let tmp = TempDir::new("present-ranges");
    // One 256 KiB blob, reported present 64 KiB at a time.
    let base = Base::new(&tmp, 256 * KIB, &[(0, 256 * KIB)], 256 * KIB as usize);
    let disk = base.lazy(tmp.path().join("job.upper"));
    base.switches.unit.store(64 * KIB, Ordering::Relaxed);
    let check = |at: u64, len: u64, resolves: u64| {
        assert_eq!(
            read(&disk, at, len),
            base.bytes[at as usize..(at + len) as usize]
        );
        assert_eq!(base.resolves(), resolves, "after reading {len} at {at}");
    };

    check(0, PAGE, 1);
    check(128 * KIB, PAGE, 2);
    // The first range was not forgotten when the second came.
    check(8 * KIB, PAGE, 2);
    check(64 * KIB + 100, PAGE, 3);
    // Three ranges that touch are one: a read across all of them asks for nothing.
    check(5, 192 * KIB - 10, 3);

    // The blob's file is replaced by another with the same bytes. The next resolve returns the
    // new file, and what was known of the old one says nothing about it.
    let ExtentSource::Blob { blob_id, .. } = base.tree.all_runs()[0].source else {
        panic!("the disk is one blob");
    };
    let path = base.store.blob_path(&blob_id).expect("blob path");
    let copy = tmp.path().join("replacement");
    fs::copy(&path, &copy).expect("copy the blob");
    fs::rename(&copy, &path).expect("replace the blob");
    check(200 * KIB, PAGE, 4);
    check(0, PAGE, 5);
    check(8 * KIB, PAGE, 5);
    // A read that reaches outside what is known asks once, for the units it needs.
    check(180 * KIB, 20 * KIB, 6);
    check(130 * KIB, 100 * KIB, 6);
}

#[test]
fn the_descriptors_a_disk_holds_are_bounded_and_dropped_ones_are_resolved_again() {
    let tmp = TempDir::new("span-cache");
    // One blob per page.
    let pages = SPAN_CACHE_BLOBS as u64 + 40;
    let base = Base::new(&tmp, pages * PAGE, &[(0, pages * PAGE)], PAGE as usize);
    let blobs: HashSet<BlobId> = base
        .tree
        .all_runs()
        .iter()
        .filter_map(|run| match run.source {
            ExtentSource::Blob { blob_id, .. } => Some(blob_id),
            _ => None,
        })
        .collect();
    assert_eq!(blobs.len() as u64, pages);
    let disk = base.lazy(tmp.path().join("job.upper"));

    assert!(read(&disk, 0, pages * PAGE) == base.bytes);
    assert_eq!(base.resolves(), pages);
    // The last page's descriptor is held; the first page's went when the cache filled.
    assert_eq!(read(&disk, (pages - 1) * PAGE, PAGE).len(), PAGE as usize);
    assert_eq!(base.resolves(), pages);
    assert_eq!(read(&disk, 0, PAGE), base.bytes[..PAGE as usize]);
    assert_eq!(base.resolves(), pages + 1);
    assert!(read(&disk, 0, pages * PAGE) == base.bytes);
}

#[test]
fn out_of_range_requests_are_refused_and_empty_ones_do_nothing() {
    let tmp = TempDir::new("bounds");
    let base = Base::patterned(&tmp);
    let disk = base.lazy(tmp.path().join("job.upper"));
    let len = disk.len();
    assert!(!disk.is_empty());

    let mut one = [0u8; 1];
    assert_eq!(
        disk.read_at(len, &mut one).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(disk.read_at(u64::MAX, &mut one).is_err());
    assert!(disk.write_at(len - 1, &[1, 2]).is_err());
    assert!(disk.write_at(u64::MAX, &[1]).is_err());
    assert_eq!(disk.dirty_page_count(), 0);

    disk.read_at(len, &mut []).expect("empty read at the end");
    disk.write_at(len, &[]).expect("empty write at the end");
    assert_eq!(disk.dirty_page_count(), 0);
    assert_eq!(base.resolves(), 0);
}

#[test]
fn create_refuses_an_existing_path_and_the_upper_is_removed_on_drop_unless_kept() {
    let tmp = TempDir::new("lifecycle");
    let base = Base::patterned(&tmp);
    let path = tmp.path().join("job.upper");

    let disk = base.lazy(path.clone());
    assert_eq!(fs::metadata(&path).expect("stat").len(), 8 * MIB);
    let source = StoreSource {
        store: Arc::clone(&base.store),
        switches: Arc::clone(&base.switches),
    };
    let err = LazyJobDisk::create(base.tree.clone(), source, path.clone())
        .expect_err("the path is taken");
    assert!(matches!(err, PagerError::Io(ref e) if e.kind() == io::ErrorKind::AlreadyExists));
    assert!(
        path.exists(),
        "a refused create leaves the other disk's file"
    );
    drop(disk);
    assert!(!path.exists());

    let kept = base.lazy(path.clone());
    kept.write_at(0, &[5; 4096]).expect("write");
    kept.keep();
    drop(kept);
    let file = File::open(&path).expect("kept upper");
    let mut page = [0u8; 4096];
    file.read_exact_at(&mut page, 0).expect("read kept upper");
    assert_eq!(page, [5; 4096]);
}

fn cold_pager_disk_for_tree(
    backing: &Arc<LocalDirStore>,
    tree: &ExtentTree,
    tmp: &TempDir,
    fetch_unit_bytes: Option<usize>,
) -> (PagerDaemon, Arc<CountingStore>, LazyJobDisk<PagerClient>) {
    let store = Arc::new(CountingStore::new(Arc::clone(backing)));
    let mut cfg = PagerConfig::new(tmp.path().join("pager-cache"));
    cfg.boot_id_override = Some("test-boot".into());
    if let Some(unit) = fetch_unit_bytes {
        cfg.fetch_unit_bytes = unit;
    }
    let daemon = PagerDaemon::new(cfg, store.clone()).expect("start pager daemon");
    let sock = tmp.path().join("pager.sock");
    daemon.bind_unix(&sock).expect("bind unix");
    let job = JobId::new(101, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 9, PlacementEpoch(1)))
        .expect("register sandbox");

    let client = PagerClient::connect_unix(job, &sock).expect("connect");
    let disk = LazyJobDisk::create(tree.clone(), client, tmp.path().join("job.upper"))
        .expect("create lazy disk");
    (daemon, store, disk)
}

fn cold_pager_disk(
    base: &Base,
    tmp: &TempDir,
) -> (PagerDaemon, Arc<CountingStore>, LazyJobDisk<PagerClient>) {
    cold_pager_disk_for_tree(&base.store, &base.tree, tmp, Some(64 * KIB as usize))
}

#[test]
fn a_lazy_disk_reads_its_base_through_the_pager_daemon_and_matches_a_materialised_copy() {
    let tmp = TempDir::new("daemon");
    let base = Base::patterned(&tmp);

    let mut cfg = PagerConfig::new(tmp.path().join("pager-cache"));
    cfg.boot_id_override = Some("test-boot".into());
    let daemon = PagerDaemon::new(cfg, Arc::clone(&base.store) as Arc<dyn PagerBlobStore>)
        .expect("start pager daemon");
    let sock = tmp.path().join("pager.sock");
    daemon.bind_unix(&sock).expect("bind unix");
    let job = JobId::new(101, 1);
    daemon
        .register_sandbox(SandboxRegistration::new(job, 9, PlacementEpoch(1)))
        .expect("register sandbox");

    // The control path first: the base materialised and copied, then one write.
    let copied = {
        let mut source = PagerClient::connect_unix(job, &sock).expect("connect");
        let cache = BaseDiskCache::new(tmp.path().join("bases"));
        let base_file = cache
            .ensure(base.tree.root_blob(), &base.tree, &mut source)
            .expect("materialise");
        JobDisk::create(&base_file, base.tree.clone(), tmp.path().join("copy.img"))
            .expect("create copied disk")
    };
    copied
        .write_at(4 * MIB + 100, &[0x42; 5000])
        .expect("write");
    let mut want = vec![0u8; 8 * MIB as usize];
    copied.read_at(0, &mut want).expect("read the copy");

    let client = PagerClient::connect_unix(job, &sock).expect("connect");
    let disk = LazyJobDisk::create(base.tree.clone(), client, tmp.path().join("job.upper"))
        .expect("create lazy disk");

    // One page first: one blob is asked for.
    let at = 4 * MIB;
    assert_eq!(
        read(&disk, at, PAGE),
        base.bytes[at as usize..(at + PAGE) as usize]
    );
    assert_eq!(disk.stats().base_resolves, 1);

    assert!(read(&disk, 0, 8 * MIB) == base.bytes);
    disk.write_at(4 * MIB + 100, &[0x42; 5000]).expect("write");
    assert!(read(&disk, 0, 8 * MIB) == want);

    let (lazy_tree, _) = disk.capture(base.store.as_ref()).expect("lazy capture");
    let (copied_tree, _) = copied.capture(base.store.as_ref()).expect("copied capture");
    assert_eq!(lazy_tree.root_blob(), copied_tree.root_blob());
    // The lazy disk holds what it wrote; the copy holds the base's data as well.
    assert!(allocated_bytes(disk.path()) < allocated_bytes(copied.path()));
}

#[test]
fn a_cold_page_of_a_written_tree_costs_its_sidecar_and_one_unit_through_the_pager() {
    let tmp = TempDir::new("sidecar");
    let base = Base::new(
        &tmp,
        8 * MIB,
        &[
            (0, 2 * MIB),
            (4 * MIB - PAGE, 200 * KIB),
            (8 * MIB - PAGE, PAGE),
        ],
        2 * MIB as usize,
    );
    let at = MIB + PAGE;
    let page = &base.bytes[at as usize..(at + PAGE) as usize];

    let (_daemon, store, disk) = cold_pager_disk(&base, &tmp);
    assert_eq!(read(&disk, at, PAGE), page);
    assert_eq!(disk.stats().base_resolves, 1);
    assert_eq!(
        store.reads(),
        Reads {
            sidecar: 1,
            sidecar_bytes: rvisor_blob::LEAF_MANIFEST_HEADER_LEN as u64
                + (2 * MIB / (64 * KIB)) * 32,
            head: 1,
            range: 1,
            range_bytes: 64 * KIB,
            ..Default::default()
        }
    );

    // The same page with an empty worker cache once the writer's sidecars are gone.
    fs::remove_dir_all(base.store.root().join("lm")).expect("remove the sidecars");
    let cold = TempDir::new("no-sidecars");
    let (_cold_daemon, cold_store, cold_disk) = cold_pager_disk(&base, &cold);
    assert_eq!(read(&cold_disk, at, PAGE), page);
    let without = cold_store.reads();
    assert_eq!((without.sidecar, without.sidecar_bytes), (1, 0));
    assert_eq!((without.get, without.get_bytes), (1, 2 * MIB));
}

#[test]
fn lazy_disk_capture_writes_verified_sidecars_for_new_delta_blobs() {
    let tmp = TempDir::new("lazy-capture-sidecars");
    let base = Base::patterned(&tmp);
    let base_blobs: HashSet<BlobId> = base
        .tree
        .all_runs()
        .into_iter()
        .filter_map(|run| match run.source {
            ExtentSource::Blob { blob_id, .. } => Some(blob_id),
            _ => None,
        })
        .collect();
    assert!(!base_blobs.is_empty());

    // Remove base sidecars so only sidecars written by capture can exist afterwards.
    fs::remove_dir_all(base.store.root().join("lm")).expect("remove base sidecars");

    let disk = base.lazy(tmp.path().join("job.upper"));

    // Clean capture writes no blobs and no sidecars.
    let (clean_tree, clean_stats) = disk.capture(base.store.as_ref()).expect("clean capture");
    assert_eq!(clean_tree.root_blob(), base.tree.root_blob());
    assert_eq!(clean_stats.data_blobs_written, 0);
    for id in &base_blobs {
        assert_eq!(base.store.get_leaf_manifest_sidecar(id).unwrap(), None);
    }

    // Write 144 KiB across two regions (with 64 KiB blob_cap -> 3 new delta blobs) plus a zeroed
    // page override.
    let mut rng = Rng(0x51DE_CA25);
    disk.write_at(MIB, &rng.bytes(96 * KIB as usize))
        .expect("write region 1");
    disk.write_at(5 * MIB, &rng.bytes(48 * KIB as usize))
        .expect("write region 2");
    disk.write_at(0, &[0u8; PAGE as usize])
        .expect("write zero override");

    let (cap1, stats1) = disk
        .capture_with_options(
            base.store.as_ref(),
            DiskTreeWriteOptions {
                blob_cap: 64 * KIB as usize,
                window_bytes: 64 * KIB as usize,
            },
        )
        .expect("capture_with_options");
    assert_eq!(stats1.data_blobs_written, 3);

    let mut seen = HashSet::new();
    let mut new_blobs_cap1 = 0usize;
    let mut reused_base_blobs = 0usize;
    for run in cap1.all_runs() {
        let ExtentSource::Blob { blob_id, .. } = run.source else {
            continue;
        };
        if !seen.insert(blob_id) {
            continue;
        }
        if base_blobs.contains(&blob_id) {
            reused_base_blobs += 1;
            assert_eq!(
                base.store.get_leaf_manifest_sidecar(&blob_id).unwrap(),
                None,
                "capture must not rewrite sidecars for unchanged base blobs"
            );
        } else {
            new_blobs_cap1 += 1;
            let data = base.store.get(&blob_id).expect("read delta blob");
            let (computed_id, expected_manifest) =
                LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE)
                    .expect("compute leaf manifest");
            assert_eq!(computed_id, blob_id);
            assert_eq!(
                base.store.get_leaf_manifest_sidecar(&blob_id).unwrap(),
                Some(expected_manifest),
                "capture must store a verified leaf manifest sidecar for each new delta blob"
            );
        }
    }
    assert_eq!(new_blobs_cap1, stats1.data_blobs_written);
    assert!(reused_base_blobs > 0);

    // Default-options capture (`LazyJobDisk::capture`) also writes the sidecar for its new blob.
    disk.write_at(6 * MIB, &rng.bytes(16 * KIB as usize))
        .expect("write region 3");
    let (cap2, stats2) = disk.capture(base.store.as_ref()).expect("default capture");
    assert_eq!(stats2.data_blobs_written, 1);
    let mut seen_cap2 = HashSet::new();
    let mut new_blobs_cap2 = 0usize;
    for run in cap2.all_runs() {
        let ExtentSource::Blob { blob_id, .. } = run.source else {
            continue;
        };
        if !seen_cap2.insert(blob_id) || base_blobs.contains(&blob_id) {
            continue;
        }
        new_blobs_cap2 += 1;
        let data = base.store.get(&blob_id).expect("read default delta blob");
        let (computed_id, expected_manifest) =
            LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE)
                .expect("compute leaf manifest");
        assert_eq!(computed_id, blob_id);
        assert_eq!(
            base.store.get_leaf_manifest_sidecar(&blob_id).unwrap(),
            Some(expected_manifest),
            "default capture must store a verified leaf manifest sidecar"
        );
    }
    assert_eq!(new_blobs_cap2, stats2.data_blobs_written);
}

#[test]
fn a_cold_page_of_a_captured_delta_costs_its_sidecar_and_one_unit_through_the_pager() {
    let tmp = TempDir::new("delta-cold-pager");
    let base = Base::new(&tmp, 8 * MIB, &[(0, 256 * KIB)], 256 * KIB as usize);
    let writer_disk = base.lazy(tmp.path().join("writer.upper"));

    let mut rng = Rng(0xD317_A001);
    let delta_off = 2 * MIB;
    let delta_len = 2 * MIB;
    let delta_bytes = rng.bytes(delta_len as usize);
    writer_disk
        .write_at(delta_off, &delta_bytes)
        .expect("write delta");
    let (delta_tree, stats) = writer_disk
        .capture(base.store.as_ref())
        .expect("capture delta");
    assert_eq!(stats.data_blobs_written, 1);
    assert_eq!(stats.data_bytes_written, delta_len);

    let page_in_delta = MIB + PAGE;
    let at = delta_off + page_in_delta;
    let expected_page = &delta_bytes[page_in_delta as usize..(page_in_delta + PAGE) as usize];
    let expected_sidecar_bytes =
        rvisor_blob::LEAF_MANIFEST_HEADER_LEN as u64 + (delta_len / (64 * KIB)) * 32;

    // 64 KiB fetch unit: 0 whole-blob GETs, reads the sidecar, fetches only one 64 KiB unit.
    let cold_64k = TempDir::new("delta-cold-64k");
    let (_daemon_64k, store_64k, disk_64k) =
        cold_pager_disk_for_tree(&base.store, &delta_tree, &cold_64k, Some(64 * KIB as usize));
    assert_eq!(read(&disk_64k, at, PAGE), expected_page);
    assert_eq!(disk_64k.stats().base_resolves, 1);
    assert_eq!(
        store_64k.reads(),
        Reads {
            sidecar: 1,
            sidecar_bytes: expected_sidecar_bytes,
            head: 1,
            get: 0,
            get_bytes: 0,
            range: 1,
            range_bytes: 64 * KIB,
        }
    );

    // Default 8 MiB fetch unit: still 0 whole-blob GETs, reads the sidecar, fetches one range unit.
    let cold_default = TempDir::new("delta-cold-default");
    let (_daemon_default, store_default, disk_default) =
        cold_pager_disk_for_tree(&base.store, &delta_tree, &cold_default, None);
    assert_eq!(read(&disk_default, at, PAGE), expected_page);
    assert_eq!(disk_default.stats().base_resolves, 1);
    assert_eq!(
        store_default.reads(),
        Reads {
            sidecar: 1,
            sidecar_bytes: expected_sidecar_bytes,
            head: 1,
            get: 0,
            get_bytes: 0,
            range: 1,
            range_bytes: delta_len,
        }
    );

    // Control check: once the captured sidecars are removed, a cold read falls back to a whole GET.
    fs::remove_dir_all(base.store.root().join("lm")).expect("remove sidecars");
    let cold_no_lm = TempDir::new("delta-cold-no-sidecars");
    let (_daemon_no_lm, store_no_lm, disk_no_lm) = cold_pager_disk_for_tree(
        &base.store,
        &delta_tree,
        &cold_no_lm,
        Some(64 * KIB as usize),
    );
    assert_eq!(read(&disk_no_lm, at, PAGE), expected_page);
    let without = store_no_lm.reads();
    assert_eq!((without.sidecar, without.sidecar_bytes), (1, 0));
    assert_eq!((without.get, without.get_bytes), (1, delta_len));
}
