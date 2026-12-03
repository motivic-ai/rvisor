#![forbid(unsafe_code)]

//! A job disk copied from a materialised base ([`JobDisk`]) against one whose base is read on
//! first touch ([`LazyJobDisk`]), in one run.
//!
//! `cargo bench -p rvisor-worker-pager --bench lazy_disk`
//!
//! Two disks (128 MiB with 32 MiB of data, 2 GiB with 300 MiB of data) and two ways to reach the
//! base: `store`, blob files opened straight from a local store, and `pager`, an in-process pager
//! daemon with its cache in front of the same store. Two phases for each:
//!
//! - **cold worker**: nothing prepared. What it takes until a job has read its first page, and
//!   until it has read all the disk's data. Each repeat uses a fresh base cache and pager cache.
//!   The pager runs with both the default fill unit and a 64 KiB fill unit.
//!   The store's own files stay in the host's page cache throughout: no row measures a disk read.
//! - **warm worker**: the base is materialised and every blob is in the pager cache. A fresh pair
//!   of disks per round, the two sides timed in alternating order.
//!
//! `-- --test` runs one small disk for two rounds.

#[path = "../tests/support/counting_store.rs"]
mod counting_store;
use counting_store::{CountingStore, Reads};

use std::fs::{self, File};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, DEFAULT_FILL_UNIT, DEFAULT_LEAF_SIZE, EXTENT_PAGE_SIZE, ExtentTree, LocalDirStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    BaseDiskCache, BlobRangeSource, DiskTreeWriteOptions, JobDisk, LazyJobDisk, PagerClient,
    PagerConfig, PagerDaemon, PagerError, ResolvedRange, SandboxRegistration, write_disk_tree,
};

const PAGE: u64 = EXTENT_PAGE_SIZE;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const READ_BYTES: usize = 64 * 1024;
const RANDOM_OPS: u64 = 8192;
const COLD_REPEATS: usize = 3;
const ROUNDS: usize = 8;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-bench-lazy-disk-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create bench temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// How a disk reaches its base's blobs.
enum Source {
    Store(Arc<LocalDirStore>),
    Pager(Box<PagerClient>),
}

impl BlobRangeSource for Source {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        match self {
            Self::Store(_) => self.resolve_range(blob_id, offset, len).map(Some),
            Self::Pager(client) => client.query_present(blob_id, offset, len),
        }
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        match self {
            Self::Store(store) => {
                let file = File::open(store.blob_path(&blob_id)?)?;
                let total_len = file.metadata()?.len();
                Ok(ResolvedRange {
                    file,
                    present_offset: 0,
                    present_len: total_len,
                    total_len,
                })
            }
            Self::Pager(client) => client.resolve_range(blob_id, offset, len),
        }
    }
}

/// A worker: where sources come from, and its cache of materialised bases.
struct Worker {
    store: Arc<LocalDirStore>,
    pager: Option<(PagerDaemon, PathBuf, Arc<CountingStore>)>,
    bases: BaseDiskCache,
    dir: TempDir,
}

impl Worker {
    fn new(store: &Arc<LocalDirStore>, unit: Option<usize>) -> Self {
        let dir = TempDir::new("worker");
        let pager = unit.map(|unit| {
            let mut cfg = PagerConfig::new(dir.0.join("pager-cache"));
            cfg.max_cache_bytes = 8 * GIB;
            cfg.fetch_unit_bytes = unit;
            let origin = Arc::new(CountingStore::new(Arc::clone(store)));
            let daemon = PagerDaemon::new(cfg, origin.clone()).expect("start pager");
            let sock = dir.0.join("pager.sock");
            daemon.bind_unix(&sock).expect("bind pager socket");
            (daemon, sock, origin)
        });
        Self {
            store: Arc::clone(store),
            pager,
            bases: BaseDiskCache::new(dir.0.join("bases")),
            dir,
        }
    }

    /// A source for one more job. With a pager this registers the job and connects, which a job
    /// does once whichever disk it gets, so no timed section includes it.
    fn source(&self) -> Source {
        static JOBS: AtomicU64 = AtomicU64::new(1);
        match &self.pager {
            None => Source::Store(Arc::clone(&self.store)),
            Some((daemon, sock, _)) => {
                let job = JobId::new(7, JOBS.fetch_add(1, Ordering::Relaxed));
                daemon
                    .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
                    .expect("register job");
                let client = PagerClient::connect_unix(job, sock).expect("connect to pager");
                Source::Pager(Box::new(client))
            }
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        static FILES: AtomicU64 = AtomicU64::new(0);
        self.dir
            .0
            .join(format!("{name}-{}", FILES.fetch_add(1, Ordering::Relaxed)))
    }
}

enum Disk {
    Copied(JobDisk),
    Lazy(Box<LazyJobDisk<Source>>),
}

impl Disk {
    /// A job's disk on `worker`: for the copy, the base is materialised first if it is not there.
    fn start(lazy: bool, worker: &Worker, tree: &ExtentTree, mut source: Source) -> Self {
        if lazy {
            let disk = LazyJobDisk::create(tree.clone(), source, worker.path("upper"));
            Self::Lazy(Box::new(disk.expect("create lazy disk")))
        } else {
            let base = worker
                .bases
                .ensure(tree.root_blob(), tree, &mut source)
                .expect("materialise base");
            let disk = JobDisk::create(&base, tree.clone(), worker.path("copy"));
            Self::Copied(disk.expect("create copied disk"))
        }
    }

    fn read(&self, offset: u64, buf: &mut [u8]) {
        match self {
            Self::Copied(disk) => disk.read_at(offset, buf),
            Self::Lazy(disk) => disk.read_at(offset, buf),
        }
        .expect("read_at");
    }

    fn write(&self, offset: u64, buf: &[u8]) {
        match self {
            Self::Copied(disk) => disk.write_at(offset, buf),
            Self::Lazy(disk) => disk.write_at(offset, buf),
        }
        .expect("write_at");
    }

    fn flush(&self) {
        match self {
            Self::Copied(disk) => disk.flush(),
            Self::Lazy(disk) => disk.flush(),
        }
        .expect("flush");
    }

    fn capture(&self, store: &LocalDirStore) -> u64 {
        let (_, stats) = match self {
            Self::Copied(disk) => disk.capture(store),
            Self::Lazy(disk) => disk.capture(store),
        }
        .expect("capture");
        stats.data_bytes_written
    }

    fn allocated(&self) -> u64 {
        let path = match self {
            Self::Copied(disk) => disk.path(),
            Self::Lazy(disk) => disk.path(),
        };
        fs::metadata(path).expect("stat").blocks() * 512
    }
}

fn fill_pattern(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
    for chunk in buf.chunks_mut(8) {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Never a zero word, so no page is taken for a hole.
        let word = (s | 1).to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
}

/// A sparse image of `logical` bytes with `data` bytes in 16 evenly spaced regions, as a disk
/// tree in `store`. Returns the tree and the
/// `(offset, len)` of each region.
fn base(
    label: &str,
    store: &LocalDirStore,
    logical: u64,
    data: u64,
) -> (ExtentTree, Vec<(u64, u64)>) {
    let dir = TempDir::new("image");
    let path = dir.0.join("source.img");
    let file = File::create_new(&path).expect("create image");
    file.set_len(logical).expect("set_len");
    let stride = logical / 16 / PAGE * PAGE;
    let per_region = data / 16 / PAGE * PAGE;
    let mut chunk = vec![0u8; MIB as usize];
    let mut regions = Vec::new();
    for r in 0..16u64 {
        regions.push((r * stride, per_region));
        let mut done = 0;
        while done < per_region {
            let n = (per_region - done).min(MIB) as usize;
            fill_pattern(&mut chunk[..n], (r << 20) + done / MIB + 1);
            file.write_all_at(&chunk[..n], r * stride + done)
                .expect("write region");
            done += n as u64;
        }
    }
    let file = File::open(&path).expect("reopen image");
    let start = Instant::now();
    let (tree, _) =
        write_disk_tree(store, &file, DiskTreeWriteOptions::default()).expect("write_disk_tree");
    println!(
        "write_disk_tree,{label},{:.3}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    (tree, regions)
}

fn timed(f: impl FnOnce()) -> Duration {
    let started = Instant::now();
    f();
    started.elapsed()
}

/// One operation's samples for the two sides.
#[derive(Default)]
struct Row {
    copied: Vec<Duration>,
    lazy: Vec<Duration>,
}

fn spread(samples: &[Duration]) -> String {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e3).collect();
    ms.sort_by(f64::total_cmp);
    format!(
        "{:.3} [{:.3}..{:.3}]",
        ms[ms.len() / 2],
        ms[0],
        ms[ms.len() - 1]
    )
}

fn print(label: &str, source: &str, phase: &str, op: &str, row: &Row, detail: &str) {
    let median = |samples: &[Duration]| {
        let mut sorted = samples.to_vec();
        sorted.sort();
        sorted[sorted.len() / 2].as_secs_f64()
    };
    println!(
        "{label:<13} | {source:<5} | {phase:<4} | {op:<44} | {:>30} | {:>30} | {:>8.3} | {detail}",
        spread(&row.copied),
        spread(&row.lazy),
        median(&row.lazy) / median(&row.copied).max(1e-9),
    );
}

/// Every data region of the disk in `READ_BYTES` pieces.
fn read_all(disk: &Disk, regions: &[(u64, u64)], buf: &mut [u8]) {
    for &(offset, len) in regions {
        let mut done = 0;
        while done < len {
            let n = (len - done).min(READ_BYTES as u64) as usize;
            disk.read(offset + done, &mut buf[..n]);
            done += n as u64;
        }
    }
}

fn print_reads(label: &str, unit: usize, repeat: usize, lazy: bool, phase: &str, reads: Reads) {
    let side = if lazy { "lazy" } else { "copied" };
    let Reads {
        sidecar,
        sidecar_bytes,
        head,
        get,
        get_bytes,
        range,
        range_bytes,
    } = reads;
    println!(
        "{label:<13} | pager | cold | {side} {phase}, unit {unit} B, repeat {repeat} | sidecar {sidecar} ({sidecar_bytes} B), HEAD {head}, GET {get} ({get_bytes} B), range {range} ({range_bytes} B)"
    );
    println!(
        "cold_reads,{label},{unit},{repeat},{side},{phase},{sidecar},{sidecar_bytes},{head},{get},{get_bytes},{range},{range_bytes}"
    );
}

fn run(
    label: &str,
    store: &Arc<LocalDirStore>,
    tree: &ExtentTree,
    regions: &[(u64, u64)],
    unit: Option<usize>,
    rounds: usize,
    colds: usize,
) {
    let logical = tree.total_size();
    let source = match unit {
        None => "store".to_string(),
        Some(bytes) => format!("pager/{}KiB", bytes / 1024),
    };
    let source = source.as_str();
    let mut buf = vec![0u8; READ_BYTES];

    // Cold worker: a fresh worker for each side of each repeat.
    let (mut first, mut all) = (Row::default(), Row::default());
    for repeat in 0..colds {
        for lazy in [repeat % 2 == 0, repeat % 2 != 0] {
            let worker = Worker::new(store, unit);
            let source = worker.source();
            let mut disk = None;
            let to_first = timed(|| {
                let started = Disk::start(lazy, &worker, tree, source);
                started.read(regions[8].0, &mut buf[..PAGE as usize]);
                disk = Some(started);
            });
            let disk = disk.expect("disk started");
            let first_reads = worker
                .pager
                .as_ref()
                .map(|(_, _, store)| (store, store.reads()));
            let to_all = to_first + timed(|| read_all(&disk, regions, &mut buf));
            if let (Some(unit), Some((store, first_reads))) = (unit, first_reads) {
                print_reads(label, unit, repeat + 1, lazy, "first_page", first_reads);
                print_reads(label, unit, repeat + 1, lazy, "all_data", store.reads());
            }
            if lazy {
                first.lazy.push(to_first);
                all.lazy.push(to_all);
            } else {
                first.copied.push(to_first);
                all.copied.push(to_all);
            }
        }
    }
    print(
        label,
        source,
        "cold",
        "start a job and read one page",
        &first,
        "",
    );
    print(
        label,
        source,
        "cold",
        "start a job and read all its data",
        &all,
        "",
    );

    if unit == Some(DEFAULT_LEAF_SIZE as usize) {
        return;
    }
    // Warm worker: the base materialised and, through one lazy disk, every blob in the cache.
    let worker = Worker::new(store, unit);
    for lazy in [false, true] {
        let disk = Disk::start(lazy, &worker, tree, worker.source());
        read_all(&disk, regions, &mut buf);
    }

    let pages = logical / PAGE;
    let mut state = 0xD1B5_4A32_D192_ED03u64;
    let mut random_pages = |n: u64| -> Vec<u64> {
        (0..n)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 16) % pages
            })
            .collect()
    };
    // Reads land in data; whole-page writes anywhere; short writes on pages not written before.
    let data_pages: Vec<u64> = regions
        .iter()
        .flat_map(|&(offset, len)| offset / PAGE..(offset + len) / PAGE)
        .collect();
    let read_pages: Vec<u64> = random_pages(RANDOM_OPS)
        .iter()
        .map(|p| data_pages[(p % data_pages.len() as u64) as usize])
        .collect();
    let write_pages = random_pages(RANDOM_OPS);
    let written: std::collections::HashSet<u64> = write_pages.iter().copied().collect();
    let short_pages: Vec<u64> = data_pages
        .iter()
        .copied()
        .filter(|p| !written.contains(p))
        .step_by((data_pages.len() / RANDOM_OPS as usize).max(1))
        .take(RANDOM_OPS as usize)
        .collect();
    let mut page = [0u8; PAGE as usize];
    fill_pattern(&mut page, 42);
    let megabyte = {
        let mut bytes = vec![0u8; MIB as usize];
        fill_pattern(&mut bytes, 43);
        bytes
    };

    let ops = [
        "start a job",
        "read one page",
        "read all its data, 64 KiB at a time",
        "read all its data again",
        "8192 random 4 KiB reads of data",
        "8192 random 4 KiB writes",
        "the same 8192 writes again",
        "512 bytes into each of N unwritten pages",
        "flush",
        "capture",
        "write a quarter of the disk, 64 MiB at most",
        "capture again",
    ];
    let mut rows: Vec<Row> = ops.iter().map(|_| Row::default()).collect();
    let (mut at_start, mut allocated, mut captured) = ([0u64; 2], [0u64; 2], [0u64; 2]);
    let mut lazy_stats = None;
    let capture_dir = TempDir::new("captures");

    for round in 0..rounds {
        let order = [round % 2 != 0, round % 2 == 0];
        let mut disks: [Option<Disk>; 2] = [None, None];
        for lazy in order {
            let source = worker.source();
            let mut disk = None;
            let d = timed(|| disk = Some(Disk::start(lazy, &worker, tree, source)));
            at_start[usize::from(lazy)] = disk.as_ref().map_or(0, Disk::allocated);
            disks[usize::from(lazy)] = disk;
            let row = &mut rows[0];
            if lazy { &mut row.lazy } else { &mut row.copied }.push(d);
        }
        for (op, row) in rows.iter_mut().enumerate().skip(1) {
            for lazy in order {
                let disk = disks[usize::from(lazy)].as_ref().expect("disk started");
                let capture_store = || {
                    let dir = capture_dir.0.join(format!("{round}-{op}-{lazy}"));
                    LocalDirStore::open(dir).expect("open capture store")
                };
                let d = match op {
                    1 => timed(|| disk.read(regions[8].0, &mut buf[..PAGE as usize])),
                    2 | 3 => timed(|| read_all(disk, regions, &mut buf)),
                    4 => timed(|| {
                        for &p in &read_pages {
                            disk.read(p * PAGE, &mut buf[..PAGE as usize]);
                        }
                    }),
                    5 | 6 => timed(|| {
                        for &p in &write_pages {
                            disk.write(p * PAGE, &page);
                        }
                    }),
                    7 => timed(|| {
                        for &p in &short_pages {
                            disk.write(p * PAGE + 1024, &page[..512]);
                        }
                    }),
                    8 => timed(|| disk.flush()),
                    9 | 11 => {
                        let store = capture_store();
                        let mut bytes = 0;
                        let d = timed(|| bytes = disk.capture(&store));
                        captured[usize::from(lazy)] = bytes;
                        d
                    }
                    10 => timed(|| {
                        for i in 0..(logical / 4 / MIB).min(64) {
                            disk.write(logical / 4 + i * MIB, &megabyte);
                        }
                    }),
                    _ => unreachable!(),
                };
                if lazy { &mut row.lazy } else { &mut row.copied }.push(d);
            }
        }
        for lazy in order {
            let disk = disks[usize::from(lazy)].as_ref().expect("disk started");
            allocated[usize::from(lazy)] = disk.allocated();
            if let Disk::Lazy(disk) = disk {
                lazy_stats = Some(disk.stats());
            }
        }
        let _ = fs::remove_dir_all(&capture_dir.0);
    }

    for (op, row) in ops.iter().zip(&rows) {
        let op = op.replace(" N ", &format!(" {} ", short_pages.len()));
        print(label, source, "warm", &op, row, "");
    }
    println!(
        "{label:<13} | {source:<5} | warm | a job's file when it starts: copied {:.1} MiB allocated, lazy {:.1} MiB; at the end of a round: copied {:.1} MiB, lazy {:.1} MiB; last capture stored {:.1} MiB and {:.1} MiB of data; lazy disk {:?}",
        at_start[0] as f64 / MIB as f64,
        at_start[1] as f64 / MIB as f64,
        allocated[0] as f64 / MIB as f64,
        allocated[1] as f64 / MIB as f64,
        captured[0] as f64 / MIB as f64,
        captured[1] as f64 / MIB as f64,
        lazy_stats.expect("a lazy disk ran"),
    );
}

fn main() {
    let quick = std::env::args().any(|a| a == "--test");
    let load = || fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("load average at start: {}", load().trim());
    println!("temp dir: {}", std::env::temp_dir().display());
    let (rounds, colds) = if quick {
        (2, 1)
    } else {
        (ROUNDS, COLD_REPEATS)
    };
    println!(
        "ms as median [min..max]; cold over {colds} fresh workers per side, warm over {rounds} rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians"
    );
    println!(
        "{:<13} | {:<5} | {:<4} | {:<44} | {:>30} | {:>30} | {:>8} |",
        "disk", "base", "", "operation", "copied ms", "lazy ms", "ratio"
    );
    let disks: &[(&str, u64, u64)] = if quick {
        &[("16MiB/4MiB", 16 * MIB, 4 * MIB)]
    } else {
        &[
            ("128MiB/32MiB", 128 * MIB, 32 * MIB),
            ("2GiB/300MiB", 2 * GIB, 300 * MIB),
        ]
    };
    println!("record,disk,write_disk_tree_ms");
    println!(
        "record,disk,fetch_unit_bytes,repeat,disk_mode,milestone,sidecar_reads,sidecar_bytes,heads,gets,get_bytes,ranges,range_bytes"
    );
    for &(label, logical, data) in disks {
        let store_dir = TempDir::new("store");
        let store = Arc::new(LocalDirStore::open(store_dir.0.join("store")).expect("open store"));
        let (tree, regions) = base(label, &store, logical, data);
        for unit in [
            None,
            Some(DEFAULT_FILL_UNIT),
            Some(DEFAULT_LEAF_SIZE as usize),
        ] {
            run(label, &store, &tree, &regions, unit, rounds, colds);
        }
    }
    println!("load average at end: {}", load().trim());
}
