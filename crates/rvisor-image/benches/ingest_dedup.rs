#![forbid(unsafe_code)]

//! Small-file deduplication key benchmark for `rvisor-image` (#2335).
//!
//! Measures the whole-ingest baseline (`ingest_rootfs_tar`) alongside four dedup-key strategies
//! over the exact packable small-file payload stream (`0 < len <= pack_limit`, 64 KiB default):
//!
//! 1. `sha2-single`: `sha2::Sha256::digest` one file at a time (current `ingest.rs` behavior).
//! 2. `rotary-batch`: batched `rotary_sha256::hash_many` over groups of packable files.
//! 3. `fxhash-verify-mem`: fast 64-bit non-cryptographic hash keyed on `(len, hash64)` with
//!    full byte-for-byte verification against the in-memory budget prefix (256 MiB, falling back
//!    to spool `pread` past the budget, matching `IngestOptions::default().small_file_memory_budget`).
//! 4. `fxhash-verify-spool`: same 64-bit non-cryptographic hash, always verifying candidate
//!    matches by `FileExt::read_exact_at` (`pread`) from the contiguous spool file.
//!
//! Run with:
//! ```text
//! cargo bench -p rvisor-image --bench ingest_dedup -- \
//!     [--corpora files-50000,files-2000000] [--seed 1971] [--reps 3] \
//!     [--batch-size 32] [--work <dir>] [--dup-pct 0]
//! ```

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, File, OpenOptions};
use std::hint::black_box;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::LocalDirStore;
use rvisor_image::{
    CorpusSpec, DEFAULT_CORPUS_SEED, DEFAULT_SMALL_FILE_THRESHOLD, ImageConfig, IngestOptions,
    ingest_rootfs_tar,
};
use sha2::{Digest as _, Sha256};
use tar::{Archive, EntryType};

const USAGE: &str = "usage: ingest_dedup [--corpora files-50000,files-2000000] [--seed 1971] [--reps 3] [--batch-size 32] [--work <dir>] [--dup-pct 0]";
const MIB: usize = 1 << 20;
/// Matches `IngestOptions::default().small_file_memory_budget` (256 MiB).
const IN_MEM_BUDGET: usize = 256 * MIB;
/// Sequential read chunk size when streaming multi-GiB corpora (e.g. `files-2000000`) from spool.
const STREAM_CHUNK_BYTES: usize = 4 * MIB;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Strategy {
    Sha2Single,
    RotaryBatch,
    FxhashVerifyMem,
    FxhashVerifySpool,
}

impl Strategy {
    const ALL: [Self; 4] = [
        Self::Sha2Single,
        Self::RotaryBatch,
        Self::FxhashVerifyMem,
        Self::FxhashVerifySpool,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Sha2Single => "sha2-single",
            Self::RotaryBatch => "rotary-batch",
            Self::FxhashVerifyMem => "fxhash-verify-mem",
            Self::FxhashVerifySpool => "fxhash-verify-spool",
        }
    }

    fn verify_mode(self, all_in_mem: bool) -> &'static str {
        match self {
            Self::Sha2Single | Self::RotaryBatch => "n/a",
            Self::FxhashVerifyMem => {
                if all_in_mem {
                    "mem"
                } else {
                    "hybrid_256m"
                }
            }
            Self::FxhashVerifySpool => "spool_pread",
        }
    }
}

struct Config {
    corpora: Vec<String>,
    seed: u64,
    reps: usize,
    batch_size: usize,
    work_dir: PathBuf,
    dup_pct: u8,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut corpora: Option<Vec<String>> = None;
        let mut seed = DEFAULT_CORPUS_SEED;
        let mut reps = 3usize;
        let mut batch_size = 32usize;
        let mut work_dir = std::env::temp_dir();
        let mut dup_pct = 0u8;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench" => {}
                "--corpora" => {
                    let raw = args.next().ok_or_else(|| USAGE.to_owned())?;
                    let list: Vec<String> = raw
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if list.is_empty() {
                        return Err("--corpora must list at least one corpus".to_owned());
                    }
                    corpora = Some(list);
                }
                "--seed" => {
                    seed = args
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| USAGE.to_owned())?;
                }
                "--reps" => {
                    reps = args
                        .next()
                        .and_then(|s| s.parse().ok())
                        .filter(|&r| r >= 1)
                        .ok_or_else(|| "--reps must be an integer >= 1".to_owned())?;
                }
                "--batch-size" => {
                    batch_size = args
                        .next()
                        .and_then(|s| s.parse().ok())
                        .filter(|&b| b >= 1)
                        .ok_or_else(|| "--batch-size must be an integer >= 1".to_owned())?;
                }
                "--work" => {
                    work_dir = PathBuf::from(args.next().ok_or_else(|| USAGE.to_owned())?);
                }
                "--dup-pct" => {
                    dup_pct = args
                        .next()
                        .and_then(|s| s.parse().ok())
                        .filter(|&p| p <= 99)
                        .ok_or_else(|| "--dup-pct must be an integer in 0..=99".to_owned())?;
                }
                "-h" | "--help" => return Err(USAGE.to_owned()),
                other => return Err(format!("unknown argument: {other}\n{USAGE}")),
            }
        }

        let corpora =
            corpora.unwrap_or_else(|| vec!["files-50000".to_owned(), "files-2000000".to_owned()]);
        Ok(Self {
            corpora,
            seed,
            reps,
            batch_size,
            work_dir,
            dup_pct,
        })
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(parent: &Path, label: &str) -> io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)?;
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!("rvisor-ingest-dedup-{label}-{pid}-{seq}"));
        fs::create_dir(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Copy)]
struct PackableEntry {
    offset: u64,
    len: u32,
}

struct PayloadStore {
    spool_file: File,
    entries: Vec<PackableEntry>,
    /// Contiguous prefix of `spool_file` retained in memory (up to `IN_MEM_BUDGET`).
    in_mem_prefix: Vec<u8>,
    total_bytes: u64,
    all_in_mem: bool,
}

impl PayloadStore {
    /// Extracts all packable regular files (`0 < len <= pack_limit`) from `tar_path` into a
    /// contiguous spool file at `spool_path`, retaining up to `IN_MEM_BUDGET` bytes in RAM.
    ///
    /// When `dup_pct > 0`, deterministically appends duplicate payloads (sampled from earlier
    /// entries) so the resulting stream has approximately `dup_pct`% duplicate files while
    /// keeping `spool_file` strictly contiguous for sequential chunked streaming.
    fn extract_from_tar(
        tar_path: &Path,
        spool_path: &Path,
        pack_limit: usize,
        dup_pct: u8,
        seed: u64,
    ) -> io::Result<Self> {
        let tar_file = File::open(tar_path)?;
        let mut archive = Archive::new(BufReader::with_capacity(MIB, tar_file));

        let raw_spool = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(spool_path)?;
        let mut writer = BufWriter::with_capacity(MIB, raw_spool);

        let mut entries = Vec::new();
        let mut in_mem_prefix = Vec::new();
        let mut filling_prefix = true;
        let mut offset = 0u64;
        let mut scratch = Vec::with_capacity(pack_limit);

        for entry_res in archive.entries()? {
            let mut entry = entry_res?;
            if entry.header().entry_type() != EntryType::Regular {
                continue;
            }
            let size = entry.header().size()?;
            if size == 0 || size > pack_limit as u64 {
                continue;
            }
            scratch.clear();
            entry.read_to_end(&mut scratch)?;
            if scratch.is_empty() || scratch.len() > pack_limit {
                continue;
            }
            let len = scratch.len();
            writer.write_all(&scratch)?;
            if filling_prefix {
                if in_mem_prefix.len() + len <= IN_MEM_BUDGET {
                    in_mem_prefix.extend_from_slice(&scratch);
                } else {
                    filling_prefix = false;
                }
            }
            entries.push(PackableEntry {
                offset,
                len: len as u32,
            });
            offset += len as u64;
        }

        let base_count = entries.len();
        if dup_pct > 0 && base_count > 0 {
            // Append `extra` duplicates so `extra / (base_count + extra) ~= dup_pct / 100`.
            let extra = (base_count * usize::from(dup_pct)) / usize::from(100 - dup_pct);
            writer.flush()?;
            let reader_file = writer.get_ref().try_clone()?;
            let mut dup_buf = Vec::with_capacity(pack_limit);
            let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
            for _ in 0..extra {
                state = splitmix64(state);
                let src = entries[(state as usize) % base_count];
                let len = src.len as usize;
                dup_buf.resize(len, 0);
                reader_file.read_exact_at(&mut dup_buf, src.offset)?;
                writer.write_all(&dup_buf)?;
                if filling_prefix {
                    if in_mem_prefix.len() + len <= IN_MEM_BUDGET {
                        in_mem_prefix.extend_from_slice(&dup_buf);
                    } else {
                        filling_prefix = false;
                    }
                }
                entries.push(PackableEntry {
                    offset,
                    len: src.len,
                });
                offset += len as u64;
            }
        }

        let spool_file = writer.into_inner().map_err(|e| e.into_error())?;
        let all_in_mem = in_mem_prefix.len() as u64 == offset;
        Ok(Self {
            spool_file,
            entries,
            in_mem_prefix,
            total_bytes: offset,
            all_in_mem,
        })
    }

    /// Streams all entries in canonical order in groups of at most `group_size`.
    fn for_each_batch<F>(&self, group_size: usize, mut visit: F) -> io::Result<()>
    where
        F: FnMut(&[(usize, &[u8])]) -> io::Result<()>,
    {
        if self.all_in_mem {
            let mut batch: Vec<(usize, &[u8])> = Vec::with_capacity(group_size);
            let mut start = 0usize;
            while start < self.entries.len() {
                let end = (start + group_size).min(self.entries.len());
                batch.clear();
                for (idx, entry) in self.entries[start..end].iter().enumerate() {
                    let off = entry.offset as usize;
                    let len = entry.len as usize;
                    batch.push((start + idx, &self.in_mem_prefix[off..off + len]));
                }
                visit(&batch)?;
                start = end;
            }
            return Ok(());
        }

        let mut chunk_buf: Vec<u8> = Vec::with_capacity(STREAM_CHUNK_BYTES + 64 * 1024);
        let mut start = 0usize;
        while start < self.entries.len() {
            let chunk_start_off = self.entries[start].offset;
            let mut chunk_bytes = 0usize;
            let mut end = start;
            while end < self.entries.len() {
                let len = self.entries[end].len as usize;
                if end > start && chunk_bytes + len > STREAM_CHUNK_BYTES {
                    break;
                }
                chunk_bytes += len;
                end += 1;
            }
            chunk_buf.resize(chunk_bytes, 0);
            self.spool_file
                .read_exact_at(&mut chunk_buf, chunk_start_off)?;

            let mut batch: Vec<(usize, &[u8])> = Vec::with_capacity(group_size);
            let mut sub = start;
            while sub < end {
                let sub_end = (sub + group_size).min(end);
                batch.clear();
                for (idx, entry) in self.entries[sub..sub_end].iter().enumerate() {
                    let rel = (entry.offset - chunk_start_off) as usize;
                    let len = entry.len as usize;
                    batch.push((sub + idx, &chunk_buf[rel..rel + len]));
                }
                visit(&batch)?;
                sub = sub_end;
            }
            start = end;
        }
        Ok(())
    }

    fn payload_equals(
        &self,
        cand_idx: usize,
        needle: &[u8],
        force_spool: bool,
        scratch: &mut Vec<u8>,
        spool_reads: &mut u64,
        spool_read_bytes: &mut u64,
    ) -> io::Result<bool> {
        let entry = self.entries[cand_idx];
        let len = entry.len as usize;
        if len != needle.len() {
            return Ok(false);
        }
        let end = entry.offset + u64::from(entry.len);
        if !force_spool && end <= self.in_mem_prefix.len() as u64 {
            let off = entry.offset as usize;
            return Ok(&self.in_mem_prefix[off..off + len] == needle);
        }
        scratch.resize(len, 0);
        self.spool_file.read_exact_at(scratch, entry.offset)?;
        *spool_reads += 1;
        *spool_read_bytes += len as u64;
        Ok(scratch.as_slice() == needle)
    }
}

#[derive(Clone, Copy, Debug)]
struct DedupOutcome {
    files: usize,
    unique: usize,
    duplicates: usize,
    total_bytes: u64,
    verify_checks: u64,
    spool_reads: u64,
    spool_read_bytes: u64,
    run_id_checksum: u64,
}

#[derive(Clone, Copy, Debug)]
struct RepSample {
    wall_ms: f64,
    cpu_ms: f64,
    outcome: DedupOutcome,
}

/// Compact hash bucket for `(len, hash64)` avoiding heap allocation in the collision-free case.
enum Bucket {
    One(usize, usize),
    Many(Vec<(usize, usize)>),
}

impl Bucket {
    fn push(&mut self, entry_idx: usize, run_id: usize) {
        match self {
            Self::One(first_idx, first_run) => {
                *self = Self::Many(vec![(*first_idx, *first_run), (entry_idx, run_id)]);
            }
            Self::Many(entries) => entries.push((entry_idx, run_id)),
        }
    }
}

#[inline]
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Fast word-at-a-time 64-bit non-cryptographic hash with SplitMix64 finalizer.
#[inline]
fn fxhash64(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let word = u64::from_le_bytes(tail);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[inline]
fn fold_run_id(acc: u64, run_id: usize) -> u64 {
    acc.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(run_id as u64 + 1)
}

/// Invoke `rotary_sha256::hash_many` safely in both debug and release builds (see
/// `crates/rvisor-blob/src/hash.rs` for why debug builds need an 8 MiB stack).
#[inline]
fn rotary_hash_many(slices: &[&[u8]], digests: &mut [[u8; 32]]) {
    #[cfg(debug_assertions)]
    {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("rotary-sha256-bench".into())
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(s, || {
                    rotary_sha256::hash_many(slices, digests);
                })
                .expect("spawn rotary-sha256 helper thread")
                .join()
                .expect("rotary_sha256::hash_many panicked");
        });
    }
    #[cfg(not(debug_assertions))]
    {
        rotary_sha256::hash_many(slices, digests);
    }
}

fn run_sha2_single(store: &PayloadStore, batch_size: usize) -> io::Result<DedupOutcome> {
    let mut table: HashMap<[u8; 32], usize> = HashMap::new();
    let mut next_run = 0usize;
    let mut duplicates = 0usize;
    let mut checksum = 0u64;

    store.for_each_batch(batch_size, |batch| {
        for &(_, bytes) in batch {
            let key: [u8; 32] = Sha256::digest(bytes).into();
            let run = match table.entry(key) {
                Entry::Occupied(e) => {
                    duplicates += 1;
                    *e.get()
                }
                Entry::Vacant(e) => {
                    let id = next_run;
                    next_run += 1;
                    *e.insert(id)
                }
            };
            checksum = fold_run_id(checksum, run);
        }
        Ok(())
    })?;

    Ok(DedupOutcome {
        files: store.entries.len(),
        unique: next_run,
        duplicates,
        total_bytes: store.total_bytes,
        verify_checks: 0,
        spool_reads: 0,
        spool_read_bytes: 0,
        run_id_checksum: black_box(checksum),
    })
}

fn run_rotary_batch(store: &PayloadStore, batch_size: usize) -> io::Result<DedupOutcome> {
    let mut table: HashMap<[u8; 32], usize> = HashMap::new();
    let mut next_run = 0usize;
    let mut duplicates = 0usize;
    let mut checksum = 0u64;
    let mut digests: Vec<[u8; 32]> = vec![[0u8; 32]; batch_size];

    store.for_each_batch(batch_size, |batch| {
        if batch.is_empty() {
            return Ok(());
        }
        let slices: Vec<&[u8]> = batch.iter().map(|&(_, bytes)| bytes).collect();
        let n = slices.len();
        rotary_hash_many(&slices, &mut digests[..n]);
        for &key in &digests[..n] {
            let run = match table.entry(key) {
                Entry::Occupied(e) => {
                    duplicates += 1;
                    *e.get()
                }
                Entry::Vacant(e) => {
                    let id = next_run;
                    next_run += 1;
                    *e.insert(id)
                }
            };
            checksum = fold_run_id(checksum, run);
        }
        Ok(())
    })?;

    Ok(DedupOutcome {
        files: store.entries.len(),
        unique: next_run,
        duplicates,
        total_bytes: store.total_bytes,
        verify_checks: 0,
        spool_reads: 0,
        spool_read_bytes: 0,
        run_id_checksum: black_box(checksum),
    })
}

fn run_fxhash_verify(
    store: &PayloadStore,
    batch_size: usize,
    force_spool: bool,
) -> io::Result<DedupOutcome> {
    let mut table: HashMap<(u32, u64), Bucket> = HashMap::new();
    let mut next_run = 0usize;
    let mut duplicates = 0usize;
    let mut verify_checks = 0u64;
    let mut spool_reads = 0u64;
    let mut spool_read_bytes = 0u64;
    let mut checksum = 0u64;
    let mut verify_scratch = Vec::with_capacity(DEFAULT_SMALL_FILE_THRESHOLD);

    store.for_each_batch(batch_size, |batch| {
        for &(entry_idx, bytes) in batch {
            let key = (bytes.len() as u32, fxhash64(bytes));
            let run = match table.entry(key) {
                Entry::Vacant(e) => {
                    let id = next_run;
                    next_run += 1;
                    e.insert(Bucket::One(entry_idx, id));
                    id
                }
                Entry::Occupied(mut e) => {
                    let bucket = e.get_mut();
                    let mut matched_run = None;
                    match bucket {
                        Bucket::One(cand_idx, cand_run) => {
                            verify_checks += 1;
                            if store.payload_equals(
                                *cand_idx,
                                bytes,
                                force_spool,
                                &mut verify_scratch,
                                &mut spool_reads,
                                &mut spool_read_bytes,
                            )? {
                                matched_run = Some(*cand_run);
                            }
                        }
                        Bucket::Many(candidates) => {
                            for &(cand_idx, cand_run) in candidates.iter() {
                                verify_checks += 1;
                                if store.payload_equals(
                                    cand_idx,
                                    bytes,
                                    force_spool,
                                    &mut verify_scratch,
                                    &mut spool_reads,
                                    &mut spool_read_bytes,
                                )? {
                                    matched_run = Some(cand_run);
                                    break;
                                }
                            }
                        }
                    }
                    match matched_run {
                        Some(id) => {
                            duplicates += 1;
                            id
                        }
                        None => {
                            let id = next_run;
                            next_run += 1;
                            bucket.push(entry_idx, id);
                            id
                        }
                    }
                }
            };
            checksum = fold_run_id(checksum, run);
        }
        Ok(())
    })?;

    Ok(DedupOutcome {
        files: store.entries.len(),
        unique: next_run,
        duplicates,
        total_bytes: store.total_bytes,
        verify_checks,
        spool_reads,
        spool_read_bytes,
        run_id_checksum: black_box(checksum),
    })
}

fn run_strategy(
    strategy: Strategy,
    store: &PayloadStore,
    batch_size: usize,
) -> io::Result<RepSample> {
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let outcome = match strategy {
        Strategy::Sha2Single => run_sha2_single(store, batch_size)?,
        Strategy::RotaryBatch => run_rotary_batch(store, batch_size)?,
        Strategy::FxhashVerifyMem => run_fxhash_verify(store, batch_size, false)?,
        Strategy::FxhashVerifySpool => run_fxhash_verify(store, batch_size, true)?,
    };
    let wall_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let cpu_ms = process_cpu_ns().saturating_sub(cpu0) as f64 / 1_000_000.0;
    Ok(RepSample {
        wall_ms,
        cpu_ms,
        outcome,
    })
}

fn process_cpu_ns() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

fn compile_sha_ext() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        cfg!(target_feature = "sha")
    }
    #[cfg(target_arch = "aarch64")]
    {
        cfg!(target_feature = "sha2")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

fn runtime_sha_ext() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("sha")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("sha2")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

fn min_med_max(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(f64::total_cmp);
    let min = values[0];
    let max = values[values.len() - 1];
    let med = if values.len().is_multiple_of(2) {
        0.5 * (values[values.len() / 2 - 1] + values[values.len() / 2])
    } else {
        values[values.len() / 2]
    };
    (min, med, max)
}

fn pct(part: f64, whole: f64) -> f64 {
    if whole > 0.0 {
        100.0 * part / whole
    } else {
        0.0
    }
}

fn throughput_mib_s(bytes: u64, wall_ms: f64) -> f64 {
    if wall_ms > 0.0 {
        (bytes as f64 / MIB as f64) / (wall_ms / 1_000.0)
    } else {
        0.0
    }
}

fn bench_corpus(cfg: &Config, name: &str, pack_limit: usize) -> Result<(), String> {
    let spec =
        CorpusSpec::parse(name, cfg.seed).ok_or_else(|| format!("invalid corpus name: {name}"))?;
    let tmp = TempDir::new(&cfg.work_dir, name).map_err(|e| format!("temp dir: {e}"))?;

    // 1. Write the corpus tar.
    let tar_path = tmp.path.join("corpus.tar");
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let manifest = {
        let file = File::create(&tar_path).map_err(|e| format!("create tar: {e}"))?;
        let mut tar = BufWriter::with_capacity(MIB, file);
        let m = spec
            .write_tar(&mut tar)
            .map_err(|e| format!("write tar: {e}"))?;
        tar.flush().map_err(|e| format!("flush tar: {e}"))?;
        m
    };
    let tar_wall_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    let tar_cpu_ms = process_cpu_ns().saturating_sub(cpu0) as f64 / 1_000_000.0;
    println!(
        "corpus_tar corpus={name} regular_files={} total_file_bytes={} tar_bytes={} wall_ms={tar_wall_ms:.2} cpu_ms={tar_cpu_ms:.2}",
        manifest.regular_files, manifest.total_file_bytes, manifest.tar_bytes
    );

    // 2. Measure full `ingest_rootfs_tar` as the whole-ingest reference.
    let store_dir = tmp.path.join("store");
    let ingest_spool_dir = tmp.path.join("ingest-spool");
    fs::create_dir(&ingest_spool_dir).map_err(|e| format!("create ingest spool dir: {e}"))?;
    let entries = manifest.regular_files
        + manifest.directories
        + manifest.symlinks
        + manifest.hard_link_names;
    let inode_budget = u32::try_from(2 * entries).map_err(|e| format!("inode budget: {e}"))?;
    let opts = IngestOptions {
        spool_dir: ingest_spool_dir,
        max_archive_bytes: manifest.tar_bytes,
        max_layer_uncompressed_bytes: manifest.tar_bytes,
        max_total_uncompressed_bytes: manifest.tar_bytes,
        max_layer_entries: 2 * entries,
        max_total_inodes: inode_budget,
        ..IngestOptions::default()
    };
    let (ingest_wall_ms, ingest_cpu_ms, ingest_stats) = {
        let store = LocalDirStore::open(&store_dir).map_err(|e| format!("open store: {e}"))?;
        let tar_file = File::open(&tar_path).map_err(|e| format!("open tar: {e}"))?;
        let reader = BufReader::with_capacity(MIB, tar_file);
        let cpu0 = process_cpu_ns();
        let t0 = Instant::now();
        let result = ingest_rootfs_tar(&store, reader, ImageConfig::default(), &opts)
            .map_err(|e| format!("ingest_rootfs_tar: {e}"))?;
        let wall_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let cpu_ms = process_cpu_ns().saturating_sub(cpu0) as f64 / 1_000_000.0;
        (wall_ms, cpu_ms, result.stats)
    };
    let _ = fs::remove_dir_all(&store_dir);
    println!(
        "corpus_ingest corpus={name} wall_ms={ingest_wall_ms:.2} cpu_ms={ingest_cpu_ms:.2} files={} logical_bytes={} unique_blob_bytes={} data_blobs={}",
        ingest_stats.file_count,
        ingest_stats.logical_bytes,
        ingest_stats.unique_blob_bytes,
        ingest_stats.blob_count
    );

    // 3. Extract packable small-file payloads into a contiguous spool file and drop `corpus.tar`.
    let spool_path = tmp.path.join("packable_spool.bin");
    let payload_store =
        PayloadStore::extract_from_tar(&tar_path, &spool_path, pack_limit, cfg.dup_pct, cfg.seed)
            .map_err(|e| format!("extract packable payloads: {e}"))?;
    let _ = fs::remove_file(&tar_path);

    // 4. Run all strategies in rotated order across `cfg.reps`, verifying identical dedup classes.
    let mut by_strategy: [Vec<RepSample>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut reference_outcome: Option<DedupOutcome> = None;

    for rep in 0..cfg.reps {
        for offset in 0..Strategy::ALL.len() {
            let slot = (rep + offset) % Strategy::ALL.len();
            let strategy = Strategy::ALL[slot];
            let sample = run_strategy(strategy, &payload_store, cfg.batch_size)
                .map_err(|e| format!("{name} {}: {e}", strategy.name()))?;

            if let Some(expected) = reference_outcome {
                if sample.outcome.files != expected.files
                    || sample.outcome.unique != expected.unique
                    || sample.outcome.duplicates != expected.duplicates
                    || sample.outcome.total_bytes != expected.total_bytes
                    || sample.outcome.run_id_checksum != expected.run_id_checksum
                {
                    return Err(format!(
                        "dedup equivalence mismatch on {name} rep {} strategy {}: got {:?}, expected {:?}",
                        rep + 1,
                        strategy.name(),
                        sample.outcome,
                        expected
                    ));
                }
            } else {
                reference_outcome = Some(sample.outcome);
                println!(
                    "corpus_packable corpus={name} files={} unique={} duplicates={} packable_bytes={} all_in_mem={} in_mem_prefix_bytes={}",
                    sample.outcome.files,
                    sample.outcome.unique,
                    sample.outcome.duplicates,
                    sample.outcome.total_bytes,
                    payload_store.all_in_mem,
                    payload_store.in_mem_prefix.len()
                );
            }

            let (wall_pct, cpu_pct) = if cfg.dup_pct == 0 {
                (
                    format!("{:.2}", pct(sample.wall_ms, ingest_wall_ms)),
                    format!("{:.2}", pct(sample.cpu_ms, ingest_cpu_ms)),
                )
            } else {
                ("n/a".to_owned(), "n/a".to_owned())
            };
            println!(
                "rep corpus={name} rep={} strategy={} wall_ms={:.2} cpu_ms={:.2} ingest_wall_pct={wall_pct} ingest_cpu_pct={cpu_pct} files={} unique={} duplicates={} verify_checks={} spool_reads={} spool_read_bytes={}",
                rep + 1,
                strategy.name(),
                sample.wall_ms,
                sample.cpu_ms,
                sample.outcome.files,
                sample.outcome.unique,
                sample.outcome.duplicates,
                sample.outcome.verify_checks,
                sample.outcome.spool_reads,
                sample.outcome.spool_read_bytes
            );
            by_strategy[slot].push(sample);
        }
    }

    for (slot, strategy) in Strategy::ALL.iter().copied().enumerate() {
        let samples = &by_strategy[slot];
        let (w_min, w_med, w_max) = min_med_max(samples.iter().map(|s| s.wall_ms).collect());
        let (c_min, c_med, c_max) = min_med_max(samples.iter().map(|s| s.cpu_ms).collect());
        let last = samples[samples.len() - 1].outcome;
        let (wall_pct, cpu_pct) = if cfg.dup_pct == 0 {
            (
                format!("{:.2}", pct(w_med, ingest_wall_ms)),
                format!("{:.2}", pct(c_med, ingest_cpu_ms)),
            )
        } else {
            ("n/a".to_owned(), "n/a".to_owned())
        };
        println!(
            "summary corpus={name} strategy={} reps={} wall_ms_min={w_min:.2} wall_ms_med={w_med:.2} wall_ms_max={w_max:.2} cpu_ms_min={c_min:.2} cpu_ms_med={c_med:.2} cpu_ms_max={c_max:.2} ingest_wall_pct_med={wall_pct} ingest_cpu_pct_med={cpu_pct} throughput_mib_s_med={:.1} unique={} duplicates={} verify_checks={} spool_reads={} spool_read_bytes={} verify_mode={}",
            strategy.name(),
            samples.len(),
            throughput_mib_s(last.total_bytes, w_med),
            last.unique,
            last.duplicates,
            last.verify_checks,
            last.spool_reads,
            last.spool_read_bytes,
            strategy.verify_mode(payload_store.all_in_mem),
        );
    }

    Ok(())
}

fn run() -> Result<(), String> {
    let cfg = Config::parse()?;
    let default_opts = IngestOptions::default();
    let pack_limit = default_opts
        .small_file_threshold
        .min(default_opts.blob_cap.saturating_sub(1));

    // Warm up rotary-sha256 backend detection before any timed phase runs.
    let rotary_backend = rotary_sha256::backend();
    let rotary_lanes = rotary_sha256::lane_width();

    println!(
        "env arch={} os={} profile={} compile_sha_ext={} runtime_sha_ext={} rotary_backend={rotary_backend} rotary_lanes={rotary_lanes} pack_limit={pack_limit} batch_size={} reps={} seed={} dup_pct={}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        compile_sha_ext(),
        runtime_sha_ext(),
        cfg.batch_size,
        cfg.reps,
        cfg.seed,
        cfg.dup_pct
    );

    for name in &cfg.corpora {
        bench_corpus(&cfg, name, pack_limit)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}
