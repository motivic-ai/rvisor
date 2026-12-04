use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn exposure_budget_invariant_excludes_terminate_and_resets_on_pass() {
    let cfg = ExposureConfig::from_worker_flags(
        true,
        10_000,                 // 10s notice
        Some(2_000),            // 2s reserve -> 8s usable
        Some(10 * 1024 * 1024), // 10 MiB/s -> 80 MiB budget
    );
    let mut tracker = ExposureTracker::new(cfg);
    assert_eq!(tracker.budget_bytes(), Some(80 * 1024 * 1024));

    let now = Instant::now();
    let j1 = JobId::new(1, 1);
    let j2 = JobId::new(1, 2);
    let j_term = JobId::new(1, 3);

    // Terminate-outcome job is outside exposure accounting even if larger than budget.
    assert!(tracker.can_admit(500 * 1024 * 1024, PreemptionOutcome::Terminate));
    tracker.register_job(j_term, 500 * 1024 * 1024, PreemptionOutcome::Terminate, now);
    assert_eq!(tracker.total_exposure_bytes(), 0);

    // 50 MiB job fits in 80 MiB budget.
    assert!(tracker.can_admit(50 * 1024 * 1024, PreemptionOutcome::Move));
    tracker.register_job(j1, 50 * 1024 * 1024, PreemptionOutcome::Move, now);
    assert_eq!(tracker.total_exposure_bytes(), 50 * 1024 * 1024);

    // 40 MiB job would reach 90 MiB > 80 MiB -> refused!
    assert!(!tracker.can_admit(40 * 1024 * 1024, PreemptionOutcome::Move));

    // 60 MiB reaches 75% of 80 MiB -> triggers pass on j1.
    tracker.set_job_dirty_bytes(j1, 60 * 1024 * 1024);
    assert!(tracker.should_trigger_pass());
    assert_eq!(tracker.jobs_needing_pass(), vec![j1]);

    // Fork does NOT reset dirty exposure.
    tracker.record_snapshot_committed(j1, SnapshotMode::Fork, 0, Duration::from_millis(10), now);
    assert_eq!(tracker.job_exposure_bytes(j1), 60 * 1024 * 1024);

    // Committed Pass resets dirty exposure to 0 and updates EWMA drain rate.
    tracker.record_snapshot_committed(
        j1,
        SnapshotMode::Pass,
        60 * 1024 * 1024,
        Duration::from_secs(3), // 20 MiB/s sample -> EWMA rises from 10 MiB/s to 13 MiB/s
        now,
    );
    assert_eq!(tracker.job_exposure_bytes(j1), 0);
    assert_eq!(tracker.total_exposure_bytes(), 0);
    assert_eq!(tracker.drain_rate_bps(), 13 * 1024 * 1024);
    assert!(tracker.can_admit(40 * 1024 * 1024, PreemptionOutcome::Move));

    // Rebalance tightening lowers pass threshold from 75% to 50% and halves pass interval.
    tracker.register_job(j2, 60 * 1024 * 1024, PreemptionOutcome::Stop, now);
    assert!(!tracker.should_trigger_pass()); // 60 MiB < 75% of 104 MiB (78 MiB)
    tracker.set_rebalance_tightened(true);
    assert!(tracker.should_trigger_pass()); // 60 MiB >= 50% of 104 MiB (52 MiB)
    assert_eq!(
        tracker.effective_pass_interval(Duration::from_secs(20)),
        Duration::from_secs(10)
    );
}

#[test]
fn drain_order_picks_smallest_residue_first() {
    let cfg = ExposureConfig::from_worker_flags(true, 120_000, None, None);
    let mut tracker = ExposureTracker::new(cfg);
    let now = Instant::now();
    let big = JobId::new(1, 1);
    let small = JobId::new(1, 2);
    let mid = JobId::new(1, 3);
    let term = JobId::new(1, 4);

    tracker.register_job(big, 300, PreemptionOutcome::Move, now);
    tracker.register_job(small, 50, PreemptionOutcome::Stop, now);
    tracker.register_job(mid, 120, PreemptionOutcome::Move, now);
    tracker.register_job(term, 10, PreemptionOutcome::Terminate, now);

    assert_eq!(tracker.jobs_ordered_for_drain(), vec![small, mid, big]);
}

#[test]
fn local_snapshot_backend_persists_valid_index_manifest_blob_without_poisoning_ewma() {
    let tmp = TempDir::new("rvisor-worker-snap-backend");
    let cfg = ExposureConfig::from_worker_flags(true, 10_000, Some(2_000), Some(10 * 1024 * 1024));
    let mut tracker = ExposureTracker::new(cfg);
    let initial_rate = tracker.drain_rate_bps();
    let initial_budget = tracker.budget_bytes();
    let jid = JobId::new(2, 15);
    let dirty = 64 * 1024 * 1024;
    tracker.register_job(jid, dirty, PreemptionOutcome::Move, Instant::now());

    let backend = LocalSnapshotBackend;
    let exec = backend
        .execute_snapshot(SnapshotTask {
            worker_id: 9,
            job_id: jid,
            epoch: PlacementEpoch(3),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
            dirty_bytes: dirty,
            blob_dir: &tmp.0,
            warden: &SandboxControl::new(),
            timeout: WARDEN_SNAPSHOT_TIMEOUT,
        })
        .unwrap();
    assert!(!exec.manifest.is_zero());
    assert_eq!(exec.captured_parts, SnapshotParts::FS_AND_MEMORY);
    assert_eq!(exec.cleared_dirty_bytes, dirty);
    assert_eq!(
        exec.uploaded_bytes, 0,
        "local metadata-only manifest must report uploaded_bytes=0"
    );

    tracker.record_snapshot_committed(
        jid,
        SnapshotMode::Pass,
        exec.uploaded_bytes,
        exec.elapsed,
        Instant::now(),
    );
    assert_eq!(tracker.job_exposure_bytes(jid), 0);
    assert_eq!(
        tracker.drain_rate_bps(),
        initial_rate,
        "local metadata write must NOT inflate EWMA drain_rate_bps"
    );
    assert_eq!(tracker.budget_bytes(), initial_budget);

    let store = LocalDirStore::open(&tmp.0).unwrap();
    let raw = store.get(&exec.manifest).unwrap();
    let decoded = IndexEnvelope::decode(&raw).unwrap();
    assert_eq!(decoded.kind, IndexKind::Manifest);
}

#[test]
fn warden_snapshot_timeout_scales_with_gpu_vram_and_keeps_cpu_at_30s() {
    assert_eq!(warden_snapshot_timeout(false, 0), WARDEN_SNAPSHOT_TIMEOUT);
    assert_eq!(
        warden_snapshot_timeout(false, 81_920),
        WARDEN_SNAPSHOT_TIMEOUT
    );
    // 16 GiB card: 30 s + 16_384 * 3 ms = 79.152 s.
    assert_eq!(
        warden_snapshot_timeout(true, 16 * 1024),
        Duration::from_millis(30_000 + 16 * 1024 * 3)
    );
    // 32 GiB card (RTX 5090): 30 s + 32_768 * 3 ms = 128.304 s.
    assert_eq!(
        warden_snapshot_timeout(true, 32 * 1024),
        Duration::from_millis(30_000 + 32 * 1024 * 3)
    );
    // 46 GiB card (L40S): 30 s + 47_104 * 3 ms = 171.312 s.
    assert_eq!(
        warden_snapshot_timeout(true, 46 * 1024),
        Duration::from_millis(30_000 + 46 * 1024 * 3)
    );
    // 80 GiB card (H100) and overflow cap at 210 s.
    assert_eq!(
        warden_snapshot_timeout(true, 80 * 1024),
        WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
    );
    assert_eq!(
        warden_snapshot_timeout(true, u64::MAX),
        WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
    );
    // Unknown VRAM on a GPU job falls back to the 210 s cap rather than 30 s.
    assert_eq!(
        warden_snapshot_timeout(true, 0),
        WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT
    );
}
