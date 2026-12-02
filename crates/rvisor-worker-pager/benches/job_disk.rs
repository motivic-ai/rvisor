#![forbid(unsafe_code)]

//! Vivid job disk lifecycle and I/O overhead benchmark (`cargo bench -p rvisor-worker-pager --bench job_disk`).
//!
//! Measures, for a smaller disk (128 MiB logical / 32 MiB data) and the target Vivid disk
//! (2 GiB logical / 300 MiB data):
//! - `write_disk_tree` (sparse file -> `ExtentTree` in `LocalDirStore`)
//! - `materialize` (`ExtentTree` -> sparse local base file from `LocalDirStore`)
//! - `JobDisk::create` (reflink where supported vs sparse data-run copy; reports reflink status
//!   and allocated blocks of base vs copy)
//! - sequential read and 4 KiB random write throughput through `JobDisk` vs plain `File`
//! - `JobDisk::capture` after writing 1 MiB, 64 MiB, and (on 2 GiB) 1 GiB

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, EXTENT_PAGE_SIZE, ExtentTree, LocalDirStore};
use rvisor_worker_pager::{
    BlobRangeSource, DiskTreeWriteOptions, JobDisk, PagerError, ResolvedRange, materialize,
    write_disk_tree,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const COMPARE_ROUNDS: usize = 8;
const QUICK_COMPARE_ROUNDS: usize = 2;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-bench-job-disk-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create bench temp dir");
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

struct LocalDirRangeSource<'a>(&'a LocalDirStore);

impl BlobRangeSource for LocalDirRangeSource<'_> {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        _offset: u64,
        _len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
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

struct Row {
    disk: String,
    op: String,
    elapsed_ms: f64,
    mib_per_s: f64,
    detail: String,
}

fn fill_pattern(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
    let (chunks, rem) = buf.as_chunks_mut::<8>();
    for c in chunks {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Guarantee non-zero 8-byte words so pages are never accidentally all-zero.
        *c = (s | 1).to_le_bytes();
    }
    for b in rem {
        *b = 0x5a;
    }
}

/// Create a sparse disk image of `logical_bytes` with `data_bytes` of non-zero patterned data
/// spread across 16 evenly spaced regions (leaving sparse holes between them).
fn make_sparse_disk(path: &Path, logical_bytes: u64, data_bytes: u64) -> File {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .expect("create sparse disk");
    f.set_len(logical_bytes).expect("set_len");

    let regions: u64 = 16;
    let stride = (logical_bytes / regions / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
    let per_region = (data_bytes / regions / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
    let remainder = data_bytes - per_region * regions;

    let mut chunk = vec![0u8; 1024 * 1024];
    for r in 0..regions {
        let mut to_write = per_region + if r == regions - 1 { remainder } else { 0 };
        let mut off = r * stride;
        let mut idx = 0u64;
        while to_write > 0 {
            let n = usize::try_from(to_write.min(chunk.len() as u64)).unwrap();
            fill_pattern(&mut chunk[..n], (r << 20) + idx + 1);
            f.write_all_at(&chunk[..n], off).expect("write region");
            off += n as u64;
            to_write -= n as u64;
            idx += 1;
        }
    }
    f.sync_all().expect("sync source disk");
    f
}

fn allocated_mib(path: &Path) -> f64 {
    (fs::metadata(path).expect("stat").blocks() as f64 * 512.0) / (MIB as f64)
}

fn mib_s(bytes: u64, d: Duration) -> f64 {
    let secs = d.as_secs_f64();
    if secs == 0.0 {
        0.0
    } else {
        (bytes as f64 / MIB as f64) / secs
    }
}

fn median_min_max(samples: &[Duration]) -> (Duration, Duration, Duration) {
    assert!(!samples.is_empty());
    let mut sorted = samples.to_vec();
    sorted.sort();
    let min = sorted[0];
    let max = *sorted.last().expect("non-empty samples");
    let mid = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        Duration::from_secs_f64((sorted[mid - 1].as_secs_f64() + sorted[mid].as_secs_f64()) / 2.0)
    } else {
        sorted[mid]
    };
    (median, min, max)
}

/// Create a plain writable `File` copy using the exact same `JobDisk::create` path so `File` and
/// `JobDisk` benchmarks operate on identically constructed files.
fn create_plain_copy(base_file: &File, tree: &ExtentTree, path: &Path) -> File {
    let helper = JobDisk::create(base_file, tree.clone(), path).expect("copy plain target");
    helper.keep();
    drop(helper);
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open plain target")
}

/// Time two operations `op_a` (`File`) and `op_b` (`JobDisk`) interleaved over `rounds` in
/// alternating order (`A B B A ...`) so neither side consistently runs first.
fn time_interleaved<S, FA, FB>(
    rounds: usize,
    state: &mut S,
    mut op_a: FA,
    mut op_b: FB,
) -> (Vec<Duration>, Vec<Duration>)
where
    FA: FnMut(&mut S),
    FB: FnMut(&mut S),
{
    let mut samples_a = Vec::with_capacity(rounds);
    let mut samples_b = Vec::with_capacity(rounds);
    for round in 0..rounds {
        if round.is_multiple_of(2) {
            let t0 = Instant::now();
            op_a(state);
            samples_a.push(t0.elapsed());

            let t0 = Instant::now();
            op_b(state);
            samples_b.push(t0.elapsed());
        } else {
            let t0 = Instant::now();
            op_b(state);
            samples_b.push(t0.elapsed());

            let t0 = Instant::now();
            op_a(state);
            samples_a.push(t0.elapsed());
        }
    }
    (samples_a, samples_b)
}

#[allow(clippy::too_many_arguments)]
fn run_disk_suite(
    label: &str,
    logical_bytes: u64,
    data_bytes: u64,
    seq_read_bytes: u64,
    rand_write_pages: usize,
    compare_rounds: usize,
    capture_sizes: &[u64],
    rows: &mut Vec<Row>,
) {
    let tmp = TempDir::new(label);
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_path = tmp.path().join("source.img");
    let src_file = make_sparse_disk(&src_path, logical_bytes, data_bytes);
    let src_alloc = allocated_mib(&src_path);

    // 1. File -> disk tree.
    let t0 = Instant::now();
    let (tree, wstats) = write_disk_tree(&store, &src_file, DiskTreeWriteOptions::default())
        .expect("write_disk_tree");
    let d_write = t0.elapsed();
    rows.push(Row {
        disk: label.to_owned(),
        op: "write_disk_tree".to_owned(),
        elapsed_ms: d_write.as_secs_f64() * 1e3,
        mib_per_s: mib_s(wstats.extent.data_bytes_written, d_write),
        detail: format!(
            "data={:.1}MiB blobs={} holes_skipped={:.1}MiB src_alloc={src_alloc:.1}MiB",
            wstats.extent.data_bytes_written as f64 / MIB as f64,
            wstats.extent.data_blobs_written,
            wstats.hole_bytes_skipped as f64 / MIB as f64,
        ),
    });
    drop(src_file);
    let _ = fs::remove_file(&src_path);

    // 2. Materialise from local store.
    let base_path = tmp.path().join("base.img");
    let mut range_src = LocalDirRangeSource(&store);
    let t0 = Instant::now();
    let mstats = materialize(&tree, &mut range_src, &base_path).expect("materialize");
    let d_mat = t0.elapsed();
    let base_alloc = allocated_mib(&base_path);
    rows.push(Row {
        disk: label.to_owned(),
        op: "materialize (local)".to_owned(),
        elapsed_ms: d_mat.as_secs_f64() * 1e3,
        mib_per_s: mib_s(mstats.data_bytes_written, d_mat),
        detail: format!(
            "data={:.1}MiB alloc={base_alloc:.1}MiB runs={} fetches={}",
            mstats.data_bytes_written as f64 / MIB as f64,
            mstats.runs_written,
            mstats.range_fetches,
        ),
    });

    // 3. JobDisk::create (reflink vs sparse copy).
    let base_file = File::open(&base_path).expect("open base");
    let job_create_path = tmp.path().join("job-create.img");
    let t0 = Instant::now();
    let job_create =
        JobDisk::create(&base_file, tree.clone(), &job_create_path).expect("JobDisk::create");
    let d_create = t0.elapsed();
    let copy_alloc = allocated_mib(&job_create_path);
    rows.push(Row {
        disk: label.to_owned(),
        op: "JobDisk::create".to_owned(),
        elapsed_ms: d_create.as_secs_f64() * 1e3,
        mib_per_s: mib_s(data_bytes, d_create),
        detail: format!(
            "reflinked={} base_alloc={base_alloc:.1}MiB copy_alloc={copy_alloc:.1}MiB",
            job_create.was_reflinked()
        ),
    });
    drop(job_create);

    // 4. Sequential read: plain File vs JobDisk on two identically copied, identically warmed
    //    files with the same offset sequence, interleaved in A B B A ... order.
    let read_total = seq_read_bytes.min(logical_bytes);
    let mut read_offsets: Vec<(u64, usize)> = Vec::new();
    let mut off = 0u64;
    while off < read_total {
        let n = usize::try_from((read_total - off).min(64 * 1024)).unwrap();
        read_offsets.push((off, n));
        off += n as u64;
    }

    let plain_r_path = tmp.path().join("plain-read.img");
    let plain_r_file = create_plain_copy(&base_file, &tree, &plain_r_path);
    let job_r_path = tmp.path().join("job-read.img");
    let job_r = JobDisk::create(&base_file, tree.clone(), &job_r_path).expect("create job_r");

    let mut rbuf = vec![0u8; 64 * 1024];
    // Warm both files identically before timing.
    for &(ro, n) in &read_offsets {
        plain_r_file.read_exact_at(&mut rbuf[..n], ro).unwrap();
    }
    for &(ro, n) in &read_offsets {
        job_r.read_at(ro, &mut rbuf[..n]).unwrap();
    }

    let (plain_r_samples, job_r_samples) = time_interleaved(
        compare_rounds,
        &mut rbuf,
        |buf| {
            for &(ro, n) in &read_offsets {
                plain_r_file.read_exact_at(&mut buf[..n], ro).unwrap();
            }
        },
        |buf| {
            for &(ro, n) in &read_offsets {
                job_r.read_at(ro, &mut buf[..n]).unwrap();
            }
        },
    );
    let (plain_r_med, plain_r_min, plain_r_max) = median_min_max(&plain_r_samples);
    let (job_r_med, job_r_min, job_r_max) = median_min_max(&job_r_samples);
    let read_ratio = job_r_med.as_secs_f64() / plain_r_med.as_secs_f64();
    rows.push(Row {
        disk: label.to_owned(),
        op: format!("seq_read File ({}MiB)", read_total / MIB),
        elapsed_ms: plain_r_med.as_secs_f64() * 1e3,
        mib_per_s: mib_s(read_total, plain_r_med),
        detail: format!(
            "median [{:.2}..{:.2}]ms ({compare_rounds} rounds, 64KiB pread)",
            plain_r_min.as_secs_f64() * 1e3,
            plain_r_max.as_secs_f64() * 1e3,
        ),
    });
    rows.push(Row {
        disk: label.to_owned(),
        op: format!("seq_read JobDisk ({}MiB)", read_total / MIB),
        elapsed_ms: job_r_med.as_secs_f64() * 1e3,
        mib_per_s: mib_s(read_total, job_r_med),
        detail: format!(
            "median [{:.2}..{:.2}]ms JobDisk/File={read_ratio:.3}x ({:+.2}%)",
            job_r_min.as_secs_f64() * 1e3,
            job_r_max.as_secs_f64() * 1e3,
            (read_ratio - 1.0) * 100.0,
        ),
    });
    drop(plain_r_file);
    let _ = fs::remove_file(&plain_r_path);
    drop(job_r);

    // 5. 4 KiB random write throughput: plain File vs JobDisk on two identically copied,
    //    identically warmed files with the same PRNG offset sequence, interleaved A B B A ....
    let plain_w_path = tmp.path().join("plain-write.img");
    let plain_w_file = create_plain_copy(&base_file, &tree, &plain_w_path);
    let job_w_path = tmp.path().join("job-write.img");
    let job_w = JobDisk::create(&base_file, tree.clone(), &job_w_path).expect("create job_w");

    let total_pages = logical_bytes / EXTENT_PAGE_SIZE;
    let mut offsets = Vec::with_capacity(rand_write_pages);
    let mut rng = 0xD1B5_4A32_D192_ED03u64;
    for _ in 0..rand_write_pages {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        offsets.push((rng % total_pages) * EXTENT_PAGE_SIZE);
    }
    let mut page_buf = [0u8; EXTENT_PAGE_SIZE as usize];
    fill_pattern(&mut page_buf, 42);
    let rand_total_bytes = (rand_write_pages as u64) * EXTENT_PAGE_SIZE;

    // Warm both files identically with 1 full pass of the same offset sequence before timing.
    for &wo in &offsets {
        plain_w_file.write_all_at(&page_buf, wo).unwrap();
    }
    for &wo in &offsets {
        job_w.write_at(wo, &page_buf).unwrap();
    }

    let (plain_w_samples, job_w_samples) = time_interleaved(
        compare_rounds,
        &mut (),
        |_| {
            for &wo in &offsets {
                plain_w_file.write_all_at(&page_buf, wo).unwrap();
            }
        },
        |_| {
            for &wo in &offsets {
                job_w.write_at(wo, &page_buf).unwrap();
            }
        },
    );
    let (plain_w_med, plain_w_min, plain_w_max) = median_min_max(&plain_w_samples);
    let (job_w_med, job_w_min, job_w_max) = median_min_max(&job_w_samples);
    let write_ratio = job_w_med.as_secs_f64() / plain_w_med.as_secs_f64();
    rows.push(Row {
        disk: label.to_owned(),
        op: format!("rand_w4k File ({rand_write_pages})"),
        elapsed_ms: plain_w_med.as_secs_f64() * 1e3,
        mib_per_s: mib_s(rand_total_bytes, plain_w_med),
        detail: format!(
            "{:.0} ops/s median [{:.2}..{:.2}]ms ({compare_rounds} rounds)",
            rand_write_pages as f64 / plain_w_med.as_secs_f64(),
            plain_w_min.as_secs_f64() * 1e3,
            plain_w_max.as_secs_f64() * 1e3,
        ),
    });
    rows.push(Row {
        disk: label.to_owned(),
        op: format!("rand_w4k JobDisk ({rand_write_pages})"),
        elapsed_ms: job_w_med.as_secs_f64() * 1e3,
        mib_per_s: mib_s(rand_total_bytes, job_w_med),
        detail: format!(
            "{:.0} ops/s median [{:.2}..{:.2}]ms JobDisk/File={write_ratio:.3}x ({:+.2}%)",
            rand_write_pages as f64 / job_w_med.as_secs_f64(),
            job_w_min.as_secs_f64() * 1e3,
            job_w_max.as_secs_f64() * 1e3,
            (write_ratio - 1.0) * 100.0,
        ),
    });

    drop(plain_w_file);
    let _ = fs::remove_file(&plain_w_path);
    drop(job_w);

    // 6. Capture after writing 1 MiB, 64 MiB, (and 1 GiB on 2 GiB disk).
    let mut write_chunk = vec![0u8; 1024 * 1024];
    for (idx, &cap_bytes) in capture_sizes.iter().enumerate() {
        let cap_job_path = tmp.path().join(format!("job-cap-{idx}.img"));
        let cap_job =
            JobDisk::create(&base_file, tree.clone(), &cap_job_path).expect("create capture job");
        let mut written = 0u64;
        let mut seq = 0u64;
        while written < cap_bytes {
            let n = usize::try_from((cap_bytes - written).min(write_chunk.len() as u64)).unwrap();
            fill_pattern(&mut write_chunk[..n], ((idx as u64 + 1) << 24) + seq + 1);
            cap_job.write_at(written, &write_chunk[..n]).unwrap();
            written += n as u64;
            seq += 1;
        }

        let cap_store_dir = tmp.path().join(format!("cap-store-{idx}"));
        let cap_store = LocalDirStore::open(&cap_store_dir).expect("open cap store");
        let t0 = Instant::now();
        let (_captured, cstats) = cap_job.capture(&cap_store).expect("capture");
        let d_cap = t0.elapsed();
        rows.push(Row {
            disk: label.to_owned(),
            op: format!("capture ({}MiB dirty)", cap_bytes / MIB),
            elapsed_ms: d_cap.as_secs_f64() * 1e3,
            mib_per_s: mib_s(cstats.data_bytes_written, d_cap),
            detail: format!(
                "blobs={} idx_nodes={} reused_leaves={}",
                cstats.data_blobs_written, cstats.index_nodes_written, cstats.subtrees_reused
            ),
        });
        drop(cap_job);
        let _ = fs::remove_dir_all(&cap_store_dir);
    }
}

fn main() {
    let quick = std::env::args().any(|a| a == "--test");
    let compare_rounds = if quick {
        QUICK_COMPARE_ROUNDS
    } else {
        COMPARE_ROUNDS
    };
    let load_start = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("load average at start: {}", load_start.trim());
    println!("temp dir: {}", std::env::temp_dir().display());
    println!(
        "File vs JobDisk comparison ({compare_rounds} interleaved rounds, alternating order A B B A ...):"
    );
    println!(
        "  seq_read: two separate copies made via JobDisk::create from the same base, each warmed with 1 full 64KiB sequential read pass over the measured span, then timed over the same offset sequence."
    );
    println!(
        "  rand_w4k: two separate copies made via JobDisk::create from the same base, each warmed with 1 full pass of the same PRNG 4KiB offset sequence (pre-allocating written extents and warming page cache/bitmap), then timed over that same offset sequence."
    );
    println!(
        "  Comparison rows report median elapsed_ms, median MiB/s, [min..max]ms over rounds, and JobDisk/File median ratio."
    );

    let mut rows = Vec::new();
    if quick {
        run_disk_suite(
            "16MiB/4MiB",
            16 * MIB,
            4 * MIB,
            4 * MIB,
            256,
            compare_rounds,
            &[MIB, 4 * MIB],
            &mut rows,
        );
    } else {
        run_disk_suite(
            "128MiB/32MiB",
            128 * MIB,
            32 * MIB,
            32 * MIB,
            8_192,
            compare_rounds,
            &[MIB, 64 * MIB],
            &mut rows,
        );
        run_disk_suite(
            "2GiB/300MiB",
            2 * GIB,
            300 * MIB,
            64 * MIB,
            16_384,
            compare_rounds,
            &[MIB, 64 * MIB, GIB],
            &mut rows,
        );
    }

    println!();
    println!(
        "{:<13} | {:<28} | {:>10} | {:>10} | detail",
        "disk", "operation", "elapsed_ms", "MiB/s"
    );
    println!(
        "{:-<13}-+-{:-<28}-+-{:-<10}-+-{:-<10}-+-{:-<44}",
        "", "", "", "", ""
    );
    for r in &rows {
        println!(
            "{:<13} | {:<28} | {:>10.2} | {:>10.1} | {}",
            r.disk, r.op, r.elapsed_ms, r.mib_per_s, r.detail
        );
    }
    println!();
    let load_end = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("load average at end: {}", load_end.trim());
}
