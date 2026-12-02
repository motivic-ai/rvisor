#![forbid(unsafe_code)]

//! Extent compaction benchmark for `rvisor-infra-volume`.
//!
//! Measures 3 trials (before vs after compaction in the same run) on a fragmented workload
//! (16 files × 64 scattered 4 KiB writes = 1,024 fragmented extents / 1,024 unique data blobs,
//! 4 MiB total) over `LocalDirStore`, comparing extent count, unique blob count, compaction time,
//! and full sequential read latency before vs after compaction.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench extent_compaction
//! ```

use std::collections::HashSet;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    CompactionConfig, ExtentBacking, ExtentDelta, LeaseMode, LocalWalVolumeLog, ManualClock,
    ROOT_INODE, VolumeConfig, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeService,
    VolumeServiceConfig, compact_volume_extents,
};
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

const NUM_FILES: usize = 16;
const PAGES_PER_FILE: usize = 64;
const PAGE_BYTES: usize = 4096;
const TRIALS: usize = 3;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-vol-bench-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn call(svc: &VolumeService, session_id: u64, seq: u64, request: VolumeRequest) -> VolumeResponse {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
    .expect("volume RPC failed")
}

fn count_extents_and_blobs(
    svc: &VolumeService,
    sess: u64,
    seq: &mut u64,
    inodes: &[u64],
) -> (usize, usize) {
    let mut total_extents = 0usize;
    let mut unique_blobs: HashSet<BlobId> = HashSet::new();
    for &ino in inodes {
        let cur = *seq;
        *seq += 1;
        let VolumeResponse::Getattr { extents, .. } =
            call(svc, sess, cur, VolumeRequest::Getattr { inode: ino })
        else {
            panic!("unexpected Getattr response");
        };
        total_extents += extents.len();
        for ext in extents {
            if let ExtentBacking::Blob(slice) = ext.backing {
                unique_blobs.insert(slice.blob_id);
            }
        }
    }
    (total_extents, unique_blobs.len())
}

fn read_all_files_checksum(svc: &VolumeService, volume_id: u64, inodes: &[u64]) -> (u64, usize) {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut total_bytes = 0usize;
    for &ino in inodes {
        let data = svc.read_file_bytes(volume_id, ino).expect("read file");
        total_bytes += data.len();
        for chunk in data.as_chunks::<64>().0 {
            hash ^= u64::from_le_bytes(chunk[0..8].try_into().unwrap());
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
    }
    (black_box(hash), total_bytes)
}

fn median_f64(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    sorted[sorted.len() / 2]
}

fn min_f64(values: &[f64]) -> f64 {
    values.iter().copied().fold(f64::INFINITY, f64::min)
}

fn max_f64(values: &[f64]) -> f64 {
    values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

fn run_trial(trial: usize) -> (f64, f64, f64) {
    let dir = TempDir::new("extent-compaction");
    let store = Arc::new(LocalDirStore::open(dir.path.join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(dir.path.join("wal")).expect("open wal"));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let svc = VolumeService::open(
        store.clone(),
        log,
        clock,
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open service");

    let volume_id = 1u64;
    svc.create_volume(volume_id, VolumeConfig::default())
        .expect("create volume");
    let (sess, _, _) = svc
        .open_session(
            volume_id,
            0,
            JobId {
                shard: 1,
                sequence: 1,
            },
            PlacementEpoch(1),
            Vec::new(),
        )
        .expect("open session");

    let mut seq = 1u64;
    let mut inodes = Vec::with_capacity(NUM_FILES);

    // Populate 16 files x 64 scattered 4 KiB writes = 1,024 fragmented extents (4 MiB total).
    for f_idx in 0..NUM_FILES {
        let VolumeResponse::Attr { attr } = call(
            &svc,
            sess,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: format!("file-{f_idx:02}.db"),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        ) else {
            panic!("unexpected Create response");
        };
        seq += 1;
        let ino = attr.inode;
        inodes.push(ino);

        let VolumeResponse::LeaseGranted { epoch, .. } = call(
            &svc,
            sess,
            seq,
            VolumeRequest::AcquireLease {
                inode: ino,
                mode: LeaseMode::Exclusive,
            },
        ) else {
            panic!("unexpected AcquireLease response");
        };
        seq += 1;

        // Deterministic scattered write order per file (coprime stride 29 mod 64).
        let stride = 29usize;
        let start = (f_idx * 11) % PAGES_PER_FILE;
        for step in 0..PAGES_PER_FILE {
            let page_idx = (start + step * stride) % PAGES_PER_FILE;
            let mut page = vec![((f_idx * 13 + page_idx * 7 + trial) & 0xFF) as u8; PAGE_BYTES];
            page[0..8].copy_from_slice(&((f_idx as u64) << 32 | page_idx as u64).to_le_bytes());
            let (blob_id, _) = store.put_data(&page).expect("put page blob");
            let delta = ExtentDelta {
                file_offset: (page_idx * PAGE_BYTES) as u64,
                len: PAGE_BYTES as u64,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: PAGE_BYTES as u32,
                }),
            };
            call(
                &svc,
                sess,
                seq,
                VolumeRequest::Publish {
                    inode: ino,
                    lease_epoch: epoch,
                    deltas: vec![delta],
                    mtime_unix_ms: 1_700_000_000_000 + seq,
                    expected_base_versions: None,
                },
            );
            seq += 1;
        }
    }

    let (ext_before, blobs_before) = count_extents_and_blobs(&svc, sess, &mut seq, &inodes);
    assert_eq!(ext_before, NUM_FILES * PAGES_PER_FILE);
    assert_eq!(blobs_before, NUM_FILES * PAGES_PER_FILE);

    let t_read_before = Instant::now();
    let (checksum_before, bytes_before) = read_all_files_checksum(&svc, volume_id, &inodes);
    let read_before_ms = t_read_before.elapsed().as_secs_f64() * 1_000.0;

    let t_compact = Instant::now();
    let report = compact_volume_extents(&svc, volume_id, &CompactionConfig::default())
        .expect("compact volume");
    let compact_ms = t_compact.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(report.inodes_compacted, NUM_FILES as u64);
    assert_eq!(report.inodes_skipped_conflict, 0);
    assert_eq!(report.extents_before, (NUM_FILES * PAGES_PER_FILE) as u64);
    assert_eq!(report.extents_after, NUM_FILES as u64);
    assert_eq!(report.blobs_written, NUM_FILES as u64);

    let (ext_after, blobs_after) = count_extents_and_blobs(&svc, sess, &mut seq, &inodes);
    assert_eq!(ext_after, NUM_FILES);
    assert_eq!(blobs_after, NUM_FILES);

    let t_read_after = Instant::now();
    let (checksum_after, bytes_after) = read_all_files_checksum(&svc, volume_id, &inodes);
    let read_after_ms = t_read_after.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(checksum_before, checksum_after);
    assert_eq!(bytes_before, bytes_after);
    assert_eq!(bytes_after, NUM_FILES * PAGES_PER_FILE * PAGE_BYTES);

    let total_mib = (bytes_after as f64) / (1024.0 * 1024.0);
    let speedup = read_before_ms / read_after_ms.max(1e-9);
    println!(
        "  trial {trial}: extents {ext_before} -> {ext_after} | blobs {blobs_before} -> {blobs_after} | compact {compact_ms:7.3} ms | seq-read before {read_before_ms:7.3} ms ({:6.1} MiB/s) -> after {read_after_ms:7.3} ms ({:6.1} MiB/s) | speedup {speedup:5.2}x",
        total_mib / (read_before_ms / 1_000.0),
        total_mib / (read_after_ms / 1_000.0),
    );

    (read_before_ms, compact_ms, read_after_ms)
}

fn main() {
    let total_extents = NUM_FILES * PAGES_PER_FILE;
    let total_mib = (total_extents * PAGE_BYTES) as f64 / (1024.0 * 1024.0);
    println!(
        "=== rvisor-infra-volume EXTENT COMPACTION BENCHMARK ({NUM_FILES} files x {PAGES_PER_FILE} random 4 KiB writes = {total_extents} extents, {total_mib:.1} MiB, LocalDirStore, {TRIALS} trials) ==="
    );

    let mut before_ms = Vec::with_capacity(TRIALS);
    let mut compact_ms = Vec::with_capacity(TRIALS);
    let mut after_ms = Vec::with_capacity(TRIALS);

    for t in 1..=TRIALS {
        let (b, c, a) = run_trial(t);
        before_ms.push(b);
        compact_ms.push(c);
        after_ms.push(a);
    }

    let med_before = median_f64(&before_ms);
    let med_compact = median_f64(&compact_ms);
    let med_after = median_f64(&after_ms);
    let med_speedup = med_before / med_after.max(1e-9);

    println!(
        "  SUMMARY (3 trials): extents 1024 -> 16 (64.0x fewer) | blobs 1024 -> 16 (64.0x fewer)"
    );
    println!(
        "    Compaction wall time   : med {med_compact:7.3} ms (min {:7.3}, max {:7.3} ms)",
        min_f64(&compact_ms),
        max_f64(&compact_ms),
    );
    println!(
        "    Seq read BEFORE compact: med {med_before:7.3} ms (min {:7.3}, max {:7.3} ms) | {:6.1} MiB/s",
        min_f64(&before_ms),
        max_f64(&before_ms),
        total_mib / (med_before / 1_000.0),
    );
    println!(
        "    Seq read AFTER compact : med {med_after:7.3} ms (min {:7.3}, max {:7.3} ms) | {:6.1} MiB/s",
        min_f64(&after_ms),
        max_f64(&after_ms),
        total_mib / (med_after / 1_000.0),
    );
    println!("    Seq read speedup       : {med_speedup:.2}x");
}
