#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end M4 pager pin-set re-declaration (P4) and per-sandbox mapping/pin-set
//! budget (P5) integration tests for `rvisor-warden`.
//!
//! Exercises [`WardenPagerBlobStore`] against a real `PagerDaemon` over `rvisor-ring`
//! shared-memory Unix-socket IPC:
//! 1. Tight cache budget + per-sandbox `max_pinned_blobs` / `max_resident_bytes` LRU
//!    eviction, protected-blob exemption, and clean `QuotaExceeded` on budget exhaustion.
//! 2. `PagerDaemon` restart on the same Unix socket with transparent reconnect, stale FD
//!    invalidation, and automatic pin-set re-declaration verified on the restarted daemon.
//! 3. Live restored x86-64 guest surviving a `PagerDaemon` restart mid-execution while
//!    lazily faulting remaining pages under a tight cache budget (`live_frames_after_teardown == 0`).
//! 4. Two concurrent sandboxes sharing a restarted `PagerDaemon` under a tight cache
//!    budget with overlapping and disjoint pin sets.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobClass, BlobId, BlobStore, LeafManifest, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden::pager_session::{
    WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig,
};
use rvisor_worker_pager::{PagerBlobStore, PagerConfig, PagerDaemon, SandboxRegistration};

const FETCH_UNIT_64K: usize = 64 * 1024;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_blob_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut data = vec![0u8; len];
    for (i, b) in data.iter_mut().enumerate() {
        *b = seed
            .wrapping_mul(31)
            .wrapping_add((i & 0xFF) as u8)
            .wrapping_add(((i >> 8) & 0xFF) as u8);
    }
    data
}

fn store_blob_with_manifest(store: &LocalDirStore, seed: u8, len: usize) -> (BlobId, Vec<u8>) {
    let data = make_blob_payload(seed, len);
    let (id, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, rvisor_blob::DEFAULT_LEAF_SIZE)
            .expect("compute leaf manifest");
    store.put(&id, &data).expect("put blob to backing store");
    store
        .put_leaf_manifest_sidecar(&id, &manifest)
        .expect("put leaf manifest sidecar");
    (id, data)
}

fn start_pager_daemon(
    cache_dir: &Path,
    sock_path: &Path,
    backing: Arc<LocalDirStore>,
    max_cache_bytes: u64,
    jobs: &[JobId],
) -> PagerDaemon {
    let mut cfg = PagerConfig::new(cache_dir);
    cfg.max_cache_bytes = max_cache_bytes;
    // Allow sandboxes to cycle through many distinct blobs while unpinning old ones;
    // `max_cache_bytes` remains tightly enforced by the pager cache.
    cfg.max_job_bytes = Some(u64::MAX);
    cfg.fetch_unit_bytes = FETCH_UNIT_64K;

    let daemon =
        PagerDaemon::new(cfg, backing as Arc<dyn PagerBlobStore>).expect("start PagerDaemon");
    for &job_id in jobs {
        daemon
            .register_sandbox(SandboxRegistration::new(job_id, 1, PlacementEpoch(1)))
            .expect("register sandbox");
    }
    daemon
        .bind_unix(sock_path)
        .expect("bind PagerDaemon unix socket");
    daemon
}

// ============================================================================
// Test 1: Budget enforcement & LRU unpinning under tight cache budget
// ============================================================================

#[test]
fn m4_p5_budget_enforcement_lru_unpinning_and_protected_blobs() {
    let dir = TempDirGuard::new("rvisor-m4-budget");
    let blob_dir = dir.path().join("blobs");
    let cache_dir = dir.path().join("pager-cache");
    let sock_path = dir.path().join("pager.sock");
    let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

    const BLOB_COUNT: usize = 12;
    const BLOB_LEN: usize = FETCH_UNIT_64K; // 64 KiB each -> 768 KiB total

    let mut blobs = Vec::with_capacity(BLOB_COUNT);
    for i in 0..BLOB_COUNT {
        blobs.push(store_blob_with_manifest(&backing, (i + 1) as u8, BLOB_LEN));
    }

    let job = JobId::new(10, 1);
    // Tight daemon cache budget (512 KiB < 768 KiB total across 12 blobs).
    let daemon = start_pager_daemon(
        &cache_dir,
        &sock_path,
        Arc::clone(&backing),
        8 * BLOB_LEN as u64,
        &[job],
    );

    let budget = WardenPagerBudget {
        max_pinned_blobs: 4,
        max_resident_bytes: 4 * BLOB_LEN as u64,
        max_cached_fds: 4,
    };
    let store = WardenPagerBlobStore::connect_unix(
        job,
        &sock_path,
        budget,
        WardenPagerReconnectConfig::default(),
    )
    .expect("connect WardenPagerBlobStore");

    // Protect critical blob 0 BEFORE cycling through all 12 blobs.
    let critical_id = blobs[0].0;
    store.protect_blob(critical_id);
    assert!(store.is_protected(&critical_id));

    // Read all 12 blobs across 2 full passes and verify invariants after every single read.
    for _pass in 0..2 {
        for (idx, (id, expected)) in blobs.iter().enumerate() {
            let actual = store
                .get(id)
                .expect("read blob through WardenPagerBlobStore");
            assert_eq!(actual, *expected, "byte mismatch on blob {idx}");

            let pins = store.held_pins();
            let st = store.stats();
            assert!(
                pins.len() <= budget.max_pinned_blobs,
                "pinned count {} exceeded max_pinned_blobs {}",
                pins.len(),
                budget.max_pinned_blobs
            );
            assert!(
                st.active_resident_bytes <= budget.max_resident_bytes,
                "resident bytes {} exceeded max_resident_bytes {}",
                st.active_resident_bytes,
                budget.max_resident_bytes
            );
            assert!(
                st.active_cached_fds <= budget.max_cached_fds,
                "cached FDs {} exceeded max_cached_fds {}",
                st.active_cached_fds,
                budget.max_cached_fds
            );
            assert!(
                pins.contains(&critical_id),
                "protected critical blob was evicted at blob {idx}!"
            );
        }
    }

    let st = store.stats();
    assert!(
        st.budget_evictions >= 8,
        "expected >= 8 LRU budget evictions across 12 blobs with cap 4, got {st:?}"
    );

    // Protect all 4 currently pinned blobs -> resolving a 5th unpinned blob must fail
    // cleanly with QuotaExceeded rather than violating the budget or spinning.
    let current_pins: Vec<BlobId> = store.held_pins().into_iter().collect();
    assert_eq!(current_pins.len(), 4);
    for &id in &current_pins {
        store.protect_blob(id);
    }
    let unpinned_blob = blobs
        .iter()
        .map(|(id, _)| *id)
        .find(|id| !current_pins.contains(id))
        .expect("at least one blob is unpinned");
    let err = store
        .get(&unpinned_blob)
        .expect_err("all 4 pins protected; 5th blob must fail with QuotaExceeded");
    assert!(
        matches!(
            err,
            rvisor_blob::BlobError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::QuotaExceeded
        ),
        "expected QuotaExceeded BlobError, got {err:?}"
    );
    assert_eq!(store.held_pins().len(), 4);

    // Unprotect one non-critical pin and verify resolution succeeds again.
    let release_id = current_pins
        .iter()
        .copied()
        .find(|&id| id != critical_id)
        .expect("non-critical pin");
    store.unprotect_blob(release_id);
    let recovered = store
        .get(&unpinned_blob)
        .expect("unprotecting one pin restores room");
    assert_eq!(recovered.len(), BLOB_LEN);
    assert!(store.held_pins().contains(&critical_id));
    assert!(store.held_pins().contains(&unpinned_blob));

    // Also verify `put` uploads cleanly through the pager session.
    let extra_data = make_blob_payload(99, 16 * 1024);
    let (extra_id, _) =
        LeafManifest::compute(BlobClass::Data, &extra_data, rvisor_blob::DEFAULT_LEAF_SIZE)
            .expect("compute extra manifest");
    let meta = store
        .put(&extra_id, &extra_data)
        .expect("put through WardenPagerBlobStore");
    assert_eq!(meta.size, extra_data.len() as u64);
    assert_eq!(store.stats().pager_puts, 1);

    drop(store);
    daemon.shutdown();
}

// ============================================================================
// Test 2: Pager daemon restart & automatic pin-set re-declaration
// ============================================================================

#[test]
fn m4_p4_pager_restart_and_automatic_pinset_redeclaration() {
    let dir = TempDirGuard::new("rvisor-m4-restart");
    let blob_dir = dir.path().join("blobs");
    let cache_dir = dir.path().join("pager-cache");
    let sock_path = dir.path().join("pager.sock");
    let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

    const BLOB_LEN: usize = FETCH_UNIT_64K;
    let blobs: Vec<(BlobId, Vec<u8>)> = (0..6)
        .map(|i| store_blob_with_manifest(&backing, (i + 11) as u8, BLOB_LEN))
        .collect();

    let job = JobId::new(10, 2);
    let daemon1 = start_pager_daemon(
        &cache_dir,
        &sock_path,
        Arc::clone(&backing),
        8 * BLOB_LEN as u64,
        &[job],
    );

    let budget = WardenPagerBudget {
        max_pinned_blobs: 8,
        max_resident_bytes: 8 * BLOB_LEN as u64,
        max_cached_fds: 8,
    };
    let reconnect_cfg = WardenPagerReconnectConfig {
        max_reconnect_attempts: 40,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(50),
    };
    let store = WardenPagerBlobStore::connect_unix(job, &sock_path, budget, reconnect_cfg)
        .expect("connect to daemon1");

    // Resolve and pin blobs 0..4 on daemon #1.
    for (id, expected) in &blobs[0..4] {
        let got = store.get(id).expect("initial resolve on daemon1");
        assert_eq!(got, *expected);
        assert!(daemon1.cache().is_pinned(id));
    }
    let before_hit = store.stats();
    assert_eq!(before_hit.active_pinned_blobs, 4);

    // Second read of blobs 0..4 must hit local FD span cache (zero extra IPC resolves).
    for (id, expected) in &blobs[0..4] {
        let got = store.get_range(id, 4096, 4096).expect("cached range read");
        assert_eq!(got, expected[4096..8192]);
    }
    let after_hit = store.stats();
    assert_eq!(after_hit.pager_resolves, before_hit.pager_resolves);
    assert!(
        after_hit.local_span_hits >= before_hit.local_span_hits + 4,
        "expected >= 4 local span hits, got {after_hit:?}"
    );

    // Shut down PagerDaemon #1 and start PagerDaemon #2 on the SAME Unix socket & cache dir!
    daemon1.shutdown();
    drop(daemon1);

    let daemon2 = start_pager_daemon(
        &cache_dir,
        &sock_path,
        Arc::clone(&backing),
        8 * BLOB_LEN as u64,
        &[job],
    );

    // Before reconnect, daemon #2 has no pins declared yet for `job`.
    for (id, _) in &blobs[0..4] {
        assert!(!daemon2.cache().is_pinned(id));
    }

    // Trigger a read for blob 4 (not in local FD cache) WITHOUT restarting the client.
    // This hits the dead daemon #1 ring, transparently reconnects to daemon #2, flushes
    // stale local FDs, re-declares all 4 previously pinned blobs, and resolves blob 4!
    let got4 = store
        .get(&blobs[4].0)
        .expect("transparent reconnect + resolve blob 4");
    assert_eq!(got4, blobs[4].1);

    let after_reconnect = store.stats();
    assert!(
        after_reconnect.reconnects >= 1,
        "expected >= 1 transparent reconnect, got {after_reconnect:?}"
    );
    assert!(
        after_reconnect.pins_redeclared >= 4,
        "expected >= 4 pins re-declared, got {after_reconnect:?}"
    );

    // Verify PagerDaemon #2 now reports all 4 original blobs + blob 4 as pinned!
    for (idx, (id, _)) in blobs[0..5].iter().enumerate() {
        assert!(
            daemon2.cache().is_pinned(id),
            "daemon2 should have re-declared pin for blob {idx}"
        );
    }

    // Verify all blobs 0..6 read back byte-exact through daemon #2.
    for (idx, (id, expected)) in blobs.iter().enumerate() {
        let got = store.get(id).expect("read after restart");
        assert_eq!(got, *expected, "post-restart mismatch on blob {idx}");
    }

    // Exercise explicit proactive reconnect as well.
    let redeclared = store
        .force_reconnect_and_redeclare()
        .expect("explicit force_reconnect_and_redeclare");
    assert_eq!(redeclared, 6);
    assert!(store.stats().reconnects >= 2);

    drop(store);
    daemon2.shutdown();
}

// ============================================================================
// Test 4: Two sandboxes sharing a restarted PagerDaemon under tight budget
// ============================================================================

#[test]
fn m4_p4_p5_two_sandboxes_sharing_restarted_pager_under_tight_budget() {
    let dir = TempDirGuard::new("rvisor-m4-two-sandboxes");
    let blob_dir = dir.path().join("blobs");
    let cache_dir = dir.path().join("pager-cache");
    let sock_path = dir.path().join("pager.sock");
    let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

    const BLOB_LEN: usize = FETCH_UNIT_64K;
    let blobs: Arc<Vec<(BlobId, Vec<u8>)>> = Arc::new(
        (0..10)
            .map(|i| store_blob_with_manifest(&backing, (i + 30) as u8, BLOB_LEN))
            .collect(),
    );

    let job_a = JobId::new(10, 41);
    let job_b = JobId::new(10, 42);
    // Tight daemon cache budget: 7 * 64 KiB = 448 KiB (< 640 KiB total across 10 blobs,
    // comfortably fits both sandboxes' 3-blob active working sets + overlap).
    let daemon1 = start_pager_daemon(
        &cache_dir,
        &sock_path,
        Arc::clone(&backing),
        7 * BLOB_LEN as u64,
        &[job_a, job_b],
    );

    let per_sandbox_budget = WardenPagerBudget {
        max_pinned_blobs: 3,
        max_resident_bytes: 3 * BLOB_LEN as u64,
        max_cached_fds: 3,
    };
    let reconnect_cfg = WardenPagerReconnectConfig {
        max_reconnect_attempts: 50,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(50),
    };

    let store_a = Arc::new(
        WardenPagerBlobStore::connect_unix(job_a, &sock_path, per_sandbox_budget, reconnect_cfg)
            .expect("connect sandbox A"),
    );
    let store_b = Arc::new(
        WardenPagerBlobStore::connect_unix(job_b, &sock_path, per_sandbox_budget, reconnect_cfg)
            .expect("connect sandbox B"),
    );

    // Sandbox A protects shared blob 0 and pins {0, 2, 3}.
    // Sandbox B protects shared blob 1 and pins {1, 6, 7}.
    store_a.protect_blob(blobs[0].0);
    store_b.protect_blob(blobs[1].0);
    for &idx in &[0usize, 2, 3] {
        assert_eq!(store_a.get(&blobs[idx].0).unwrap(), blobs[idx].1);
    }
    for &idx in &[1usize, 6, 7] {
        assert_eq!(store_b.get(&blobs[idx].0).unwrap(), blobs[idx].1);
    }
    assert_eq!(store_a.held_pins().len(), 3);
    assert_eq!(store_b.held_pins().len(), 3);

    // Restart PagerDaemon on the same socket & cache dir!
    daemon1.shutdown();
    drop(daemon1);
    let daemon2 = start_pager_daemon(
        &cache_dir,
        &sock_path,
        Arc::clone(&backing),
        7 * BLOB_LEN as u64,
        &[job_a, job_b],
    );

    // Drive both sandboxes concurrently across overlapping and disjoint blobs after restart.
    let a_store = Arc::clone(&store_a);
    let a_blobs = Arc::clone(&blobs);
    let t_a = thread::spawn(move || {
        for &idx in &[4usize, 5, 1, 0, 2, 4] {
            let got = a_store
                .get(&a_blobs[idx].0)
                .expect("sandbox A post-restart read");
            assert_eq!(got, a_blobs[idx].1);
            assert!(a_store.held_pins().len() <= 3);
            assert!(a_store.held_pins().contains(&a_blobs[0].0));
        }
    });

    let b_store = Arc::clone(&store_b);
    let b_blobs = Arc::clone(&blobs);
    let t_b = thread::spawn(move || {
        for &idx in &[8usize, 9, 0, 1, 6, 8] {
            let got = b_store
                .get(&b_blobs[idx].0)
                .expect("sandbox B post-restart read");
            assert_eq!(got, b_blobs[idx].1);
            assert!(b_store.held_pins().len() <= 3);
            assert!(b_store.held_pins().contains(&b_blobs[1].0));
        }
    });

    t_a.join().expect("sandbox A thread panicked");
    t_b.join().expect("sandbox B thread panicked");

    let sa = store_a.stats();
    let sb = store_b.stats();
    assert!(sa.reconnects >= 1, "sandbox A should reconnect: {sa:?}");
    assert!(sb.reconnects >= 1, "sandbox B should reconnect: {sb:?}");
    assert!(
        sa.pins_redeclared >= 3,
        "sandbox A should re-declare >= 3 pins: {sa:?}"
    );
    assert!(
        sb.pins_redeclared >= 3,
        "sandbox B should re-declare >= 3 pins: {sb:?}"
    );
    assert!(
        sa.budget_evictions >= 2,
        "sandbox A should evict under cap 3: {sa:?}"
    );
    assert!(
        sb.budget_evictions >= 2,
        "sandbox B should evict under cap 3: {sb:?}"
    );
    assert!(sa.active_resident_bytes <= per_sandbox_budget.max_resident_bytes);
    assert!(sb.active_resident_bytes <= per_sandbox_budget.max_resident_bytes);
    assert!(daemon2.cache().is_pinned(&blobs[0].0));
    assert!(daemon2.cache().is_pinned(&blobs[1].0));

    drop(store_a);
    drop(store_b);
    daemon2.shutdown();
}

// ============================================================================
// Test 3: Live restored x86-64 guest survives PagerDaemon restart mid-execution
// ============================================================================

#[cfg(target_arch = "x86_64")]
mod live_x86_64_guest_restart {
    use super::*;

    use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
    use std::time::Instant;

    use rvisor_kernel_abi::elf::{
        ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
    };
    use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_protocol::HostArch;
    use rvisor_warden::image::ResolvedColdBoot;
    use rvisor_warden::runtime::{RunningSandbox, set_console_sink};
    use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

    const PAGE_SIZE: usize = 4096;
    const SALT_LIVE: u64 = 0x5A17_BEEF_CAFE_0000;

    struct ConsoleCapture {
        buf: Mutex<Vec<u8>>,
        cv: Condvar,
    }

    impl ConsoleCapture {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                buf: Mutex::new(Vec::new()),
                cv: Condvar::new(),
            })
        }

        fn push(&self, bytes: &[u8]) {
            let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            g.extend_from_slice(bytes);
            self.cv.notify_all();
        }

        fn clear(&self) {
            let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            g.clear();
        }

        fn text(&self) -> String {
            let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&g).into_owned()
        }

        fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if String::from_utf8_lossy(&g).contains(needle) {
                    return true;
                }
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let (next, _) = self
                    .cv
                    .wait_timeout(g, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                g = next;
            }
        }
    }

    struct ConsoleTestGuard {
        capture: Arc<ConsoleCapture>,
        _lock: MutexGuard<'static, ()>,
    }

    impl ConsoleTestGuard {
        fn install() -> Self {
            static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
            let lock = TEST_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let capture = ConsoleCapture::new();
            let sink_cap = Arc::clone(&capture);
            set_console_sink(Some(Arc::new(move |bytes| sink_cap.push(bytes))));
            Self {
                capture,
                _lock: lock,
            }
        }
    }

    impl Drop for ConsoleTestGuard {
        fn drop(&mut self) {
            set_console_sink(None);
        }
    }

    struct X86Asm {
        code: Vec<u8>,
        rodata: Vec<u8>,
        rodata_patches: Vec<(usize, usize)>,
        branch_patches: Vec<(usize, usize)>,
        labels: Vec<Option<usize>>,
    }

    impl X86Asm {
        fn new() -> Self {
            Self {
                code: Vec::new(),
                rodata: Vec::new(),
                rodata_patches: Vec::new(),
                branch_patches: Vec::new(),
                labels: Vec::new(),
            }
        }

        fn new_label(&mut self) -> usize {
            let id = self.labels.len();
            self.labels.push(None);
            id
        }

        fn bind_label(&mut self, id: usize) {
            self.labels[id] = Some(self.code.len());
        }

        fn add_rodata_bytes(&mut self, bytes: &[u8]) -> usize {
            while !self.rodata.len().is_multiple_of(16) {
                self.rodata.push(0);
            }
            let off = self.rodata.len();
            self.rodata.extend_from_slice(bytes);
            off
        }

        fn emit(&mut self, bytes: &[u8]) {
            self.code.extend_from_slice(bytes);
        }

        fn mov_r64_imm64(&mut self, reg: u8, imm: u64) {
            let rex = if reg >= 8 { 0x49 } else { 0x48 };
            self.emit(&[rex, 0xB8 + (reg & 7)]);
            self.emit(&imm.to_le_bytes());
        }

        fn syscall(&mut self) {
            self.emit(&[0x0F, 0x05]);
        }

        fn lea_rsi_rodata(&mut self, rodata_off: usize) {
            self.emit(&[0x48, 0x8D, 0x35]);
            let patch_at = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.rodata_patches.push((patch_at, rodata_off));
        }

        fn jcc_rel32(&mut self, opcode2: u8, label: usize) {
            self.emit(&[0x0F, opcode2]);
            let patch_at = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.branch_patches.push((patch_at, label));
        }

        fn jmp_rel32(&mut self, label: usize) {
            self.emit(&[0xE9]);
            let patch_at = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.branch_patches.push((patch_at, label));
        }

        fn emit_write_stdout(&mut self, msg: &[u8]) {
            let off = self.add_rodata_bytes(msg);
            self.mov_r64_imm64(0, 1); // SYS_write
            self.mov_r64_imm64(7, 1); // stdout
            self.lea_rsi_rodata(off);
            self.mov_r64_imm64(2, msg.len() as u64);
            self.syscall();
        }

        fn emit_nanosleep_ms(&mut self, ms: u64) {
            let tv_sec = ms / 1000;
            let tv_nsec = (ms % 1000) * 1_000_000;
            self.mov_r64_imm64(0, tv_nsec);
            self.emit(&[0x50]); // push rax
            self.mov_r64_imm64(0, tv_sec);
            self.emit(&[0x50]); // push rax
            self.emit(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
            self.emit(&[0x31, 0xF6]); // xor esi, esi
            self.mov_r64_imm64(0, 35); // SYS_nanosleep
            self.syscall();
            self.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
        }

        fn emit_exit_group(&mut self, code: u64) {
            self.mov_r64_imm64(0, 231); // SYS_exit_group
            self.mov_r64_imm64(7, code);
            self.syscall();
            self.emit(&[0x0F, 0x0B]); // ud2
        }

        fn emit_fill_pages(&mut self, start_page: u64, end_page: u64, salt: u64) {
            let start_byte = start_page * (PAGE_SIZE as u64);
            let end_byte = end_page * (PAGE_SIZE as u64);
            self.mov_r64_imm64(1, start_byte); // rcx
            self.mov_r64_imm64(2, end_byte); // rdx
            self.mov_r64_imm64(6, salt); // rsi
            let loop_lbl = self.new_label();
            let done_lbl = self.new_label();
            self.bind_label(loop_lbl);
            self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
            self.jcc_rel32(0x83, done_lbl); // jae done
            self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
            self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
            self.emit(&[0x49, 0x89, 0x04, 0x0C]); // mov [r12 + rcx], rax
            self.emit(&[0x48, 0x83, 0xC1, 0x08]); // add rcx, 8
            self.jmp_rel32(loop_lbl);
            self.bind_label(done_lbl);
        }

        fn emit_verify_pages(
            &mut self,
            start_page: u64,
            end_page: u64,
            salt: u64,
            fail_label: usize,
        ) {
            let start_byte = start_page * (PAGE_SIZE as u64);
            let end_byte = end_page * (PAGE_SIZE as u64);
            self.mov_r64_imm64(1, start_byte); // rcx
            self.mov_r64_imm64(2, end_byte); // rdx
            self.mov_r64_imm64(6, salt); // rsi
            let loop_lbl = self.new_label();
            let done_lbl = self.new_label();
            self.bind_label(loop_lbl);
            self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
            self.jcc_rel32(0x83, done_lbl); // jae done
            self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
            self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
            self.emit(&[0x49, 0x39, 0x04, 0x0C]); // cmp [r12 + rcx], rax
            self.jcc_rel32(0x85, fail_label); // jne fail
            self.emit(&[0x48, 0x83, 0xC1, 0x08]); // add rcx, 8
            self.jmp_rel32(loop_lbl);
            self.bind_label(done_lbl);
        }

        fn finish_elf(mut self) -> Vec<u8> {
            while !self.code.len().is_multiple_of(16) {
                self.code.push(0x90);
            }
            let rodata_base = self.code.len();
            for (patch_at, rodata_off) in self.rodata_patches {
                let target = rodata_base + rodata_off;
                let rel = (target as isize) - ((patch_at + 4) as isize);
                let disp = i32::try_from(rel).expect("rodata disp32 fits");
                self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
            }
            for (patch_at, label_id) in self.branch_patches {
                let target = self.labels[label_id].expect("label bound");
                let rel = (target as isize) - ((patch_at + 4) as isize);
                let disp = i32::try_from(rel).expect("branch disp32 fits");
                self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
            }

            let mut payload = self.code;
            payload.extend_from_slice(&self.rodata);

            let vaddr: u64 = 0x40_0000;
            let code_off: usize = PAGE_SIZE;
            let total_size = code_off + payload.len();
            let mut img = vec![0u8; total_size];

            let mut ehdr = Elf64Ehdr {
                e_ident: [0; 16],
                e_type: ET_EXEC,
                e_machine: EM_X86_64,
                e_version: u32::from(EV_CURRENT),
                e_entry: vaddr + (code_off as u64),
                e_phoff: ELF64_EHDR_SIZE as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: ELF64_EHDR_SIZE as u16,
                e_phentsize: ELF64_PHDR_SIZE as u16,
                e_phnum: 1,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            ehdr.e_ident[0..4].copy_from_slice(&ELF_MAGIC);
            ehdr.e_ident[4] = ELFCLASS64;
            ehdr.e_ident[5] = ELFDATA2LSB;
            ehdr.e_ident[6] = EV_CURRENT;
            img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

            let phdr = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: vaddr,
                p_paddr: vaddr,
                p_filesz: total_size as u64,
                p_memsz: total_size as u64,
                p_align: PAGE_SIZE as u64,
            };
            img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            img[code_off..total_size].copy_from_slice(&payload);
            img
        }
    }

    /// Build a two-phase x86-64 ELF64 guest that:
    /// 1. `mmap`s `total_pages` (160 pages = 640 KiB = 10 fetch units of 64 KiB) and fills every
    ///    8-byte word with `SALT_LIVE ^ byte_offset`.
    /// 2. Prints `READY\n` and sleeps `snap_sleep_ms` (host captures live STW Full snapshot here).
    /// 3. After restore, verifies pages `0..phase1_pages` (first 2 fetch units), prints `PHASE1_OK\n`,
    ///    then sleeps `restart_sleep_ms` while the host restarts `PagerDaemon` #1 -> #2.
    /// 4. Faults and verifies remaining pages `phase1_pages..total_pages` (8 fetch units that must
    ///    trigger transparent reconnect + pin re-declaration), prints `PHASE2_OK\n`, and exits 0.
    fn build_two_phase_pager_restart_guest_elf(
        total_pages: u64,
        phase1_pages: u64,
        snap_sleep_ms: u64,
        restart_sleep_ms: u64,
    ) -> Vec<u8> {
        let mut a = X86Asm::new();
        let fail_lbl = a.new_label();

        // mmap(NULL, total_pages * 4096, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)
        a.mov_r64_imm64(0, 9); // SYS_mmap
        a.mov_r64_imm64(7, 0); // addr = NULL
        a.mov_r64_imm64(6, total_pages * PAGE_SIZE as u64); // len
        a.mov_r64_imm64(2, 3); // PROT_READ | PROT_WRITE
        a.mov_r64_imm64(10, 0x22); // MAP_PRIVATE | MAP_ANONYMOUS
        a.mov_r64_imm64(8, u64::MAX); // fd = -1
        a.mov_r64_imm64(9, 0); // offset = 0
        a.syscall();
        a.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax

        // Fill all pages with deterministic pattern before snapshot.
        a.emit_fill_pages(0, total_pages, SALT_LIVE);
        a.emit_write_stdout(b"READY\n");
        a.emit_nanosleep_ms(snap_sleep_ms);

        // Phase 1 (after restore): fault & verify first `phase1_pages` pages.
        a.emit_verify_pages(0, phase1_pages, SALT_LIVE, fail_lbl);
        a.emit_write_stdout(b"PHASE1_OK\n");

        // Pause while the host shuts down PagerDaemon #1 and starts PagerDaemon #2.
        a.emit_nanosleep_ms(restart_sleep_ms);

        // Phase 2: fault & verify remaining pages across the restarted pager daemon.
        a.emit_verify_pages(phase1_pages, total_pages, SALT_LIVE, fail_lbl);
        a.emit_write_stdout(b"PHASE2_OK\n");
        a.emit_exit_group(0);

        a.bind_label(fail_lbl);
        a.emit_write_stdout(b"VERIFY_FAIL\n");
        a.emit_exit_group(42);

        a.finish_elf()
    }

    fn boot_from_elf(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
        ResolvedColdBoot {
            rootfs: None,
            elf_bytes,
            argv: vec![b"/guest".to_vec()],
            envp: Vec::new(),
            execfn: b"/guest".to_vec(),
            tty: false,
        }
    }

    #[test]
    fn m4_p4_live_restored_x86_64_guest_survives_pager_daemon_restart() {
        let console = ConsoleTestGuard::install();
        let dir = TempDirGuard::new("rvisor-m4-live-restart");
        let blob_dir = dir.path().join("blobs");
        let cache_dir = dir.path().join("pager-cache");
        let sock_path = dir.path().join("pager.sock");
        let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let local_store: Arc<dyn BlobStore> = Arc::clone(&backing) as Arc<dyn BlobStore>;

        // 160 pages = 640 KiB = 10 fetch units of 64 KiB.
        // Phase 1 faults pages 0..32 (128 KiB = 2 fetch units); Phase 2 faults pages 32..160 (512 KiB).
        const TOTAL_PAGES: u64 = 160;
        const PHASE1_PAGES: u64 = 32;
        let elf = build_two_phase_pager_restart_guest_elf(TOTAL_PAGES, PHASE1_PAGES, 450, 700);
        let mut orig =
            RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch live x86-64 guest");

        assert!(
            console.capture.wait_for("READY\n", Duration::from_secs(3)),
            "guest never emitted READY; console={:?}",
            console.capture.text()
        );

        let job1 = JobId::new(10, 301);
        let snap = orig
            .snapshot_live(
                &local_store,
                CaptureOptions::durable_full(job1, HostArch::X86_64),
            )
            .expect("capture live Full snapshot");

        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("original sandbox terminates after SIGKILL");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);
        drop(orig);
        console.capture.clear();

        // Start PagerDaemon #1 with a tight cache budget.
        let job2 = JobId::new(10, 302);
        let daemon1 = start_pager_daemon(
            &cache_dir,
            &sock_path,
            Arc::clone(&backing),
            2 * 1024 * 1024,
            &[job2],
        );

        let budget = WardenPagerBudget {
            max_pinned_blobs: 16,
            max_resident_bytes: 16 * 1024 * 1024,
            max_cached_fds: 16,
        };
        let reconnect_cfg = WardenPagerReconnectConfig {
            max_reconnect_attempts: 64,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(50),
        };
        let pager_store = Arc::new(
            WardenPagerBlobStore::connect_unix(job2, &sock_path, budget, reconnect_cfg)
                .expect("connect WardenPagerBlobStore"),
        );
        let pager_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_store) as Arc<dyn BlobStore>;

        let (mut restored, _info) = RunningSandbox::restore_native(
            &pager_dyn,
            &snap.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("lazy restore over WardenPagerBlobStore");

        // Wait until the restored guest finishes Phase 1 (faulting initial pages) and enters
        // its mid-execution pause window.
        assert!(
            console
                .capture
                .wait_for("PHASE1_OK\n", Duration::from_secs(5)),
            "restored guest never reached PHASE1_OK; console={:?}",
            console.capture.text()
        );
        assert!(
            !pager_store.held_pins().is_empty(),
            "restored guest should have pinned snapshot blobs before restart"
        );

        // Shut down PagerDaemon #1 and start PagerDaemon #2 on the SAME socket while the
        // restored guest is still alive!
        daemon1.shutdown();
        drop(daemon1);

        let daemon2 = start_pager_daemon(
            &cache_dir,
            &sock_path,
            Arc::clone(&backing),
            2 * 1024 * 1024,
            &[job2],
        );

        // Wait for the restored guest to fault its remaining 128 pages across the restarted
        // pager daemon, verify every 8-byte word, and exit 0.
        let comp = restored
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("restored guest should complete after pager restart");
        assert_eq!(
            comp.result,
            Ok(TaskExit::GroupExited(0)),
            "restored guest failed after pager restart! console={:?}",
            console.capture.text()
        );
        assert!(
            console.capture.text().contains("PHASE2_OK\n"),
            "missing PHASE2_OK marker; console={:?}",
            console.capture.text()
        );
        assert_eq!(
            comp.live_frames_after_teardown, 0,
            "restored sandbox leaked ExtentPool frames"
        );

        let st = pager_store.stats();
        assert!(
            st.reconnects >= 1,
            "expected >= 1 transparent reconnect during live guest execution, got {st:?}"
        );
        assert!(
            st.pins_redeclared >= 1,
            "expected >= 1 pin re-declared during live guest execution, got {st:?}"
        );

        drop(restored);
        drop(pager_dyn);
        drop(pager_store);
        daemon2.shutdown();
    }
}
