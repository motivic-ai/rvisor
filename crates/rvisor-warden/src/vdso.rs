//! Guest vDSO wiring: maps the host's vDSO into every guest address space and
//! keeps its `vvar` page calibrated against the sandbox's rebased clocks
//! (`TaskTables::clock_rebase`, the same clocks `clock_gettime(2)` serves).
//!
//! The `vvar` page is not part of a snapshot (it is an immutable kernel mapping);
//! a restored or cloned sandbox gets a fresh page calibrated against its restored
//! clocks before its first instruction, so no source-host counter value is ever
//! applied on the destination.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_core::{Platform, try_host};
use rvisor_kernel_mm::{MmConfig, MmManager, VdsoConfig};
use rvisor_kernel_platform::{PooledVvar, VvarData, guest_vdso_for_host};
use rvisor_kernel_task::{ClockId, ClockRebase, TaskTables, VvarClockSource};

use crate::error::WardenError;

/// Interval between `vvar` recalibrations (gVisor's timekeeper uses the same).
const RECALIBRATE_EVERY: Duration = Duration::from_secs(1);

/// `MmConfig` mapping this host's guest vDSO, if it has one.
pub(crate) fn mm_config() -> MmConfig {
    MmConfig {
        vdso: guest_vdso_for_host().map(|(vvar_va, vdso_va, image)| VdsoConfig {
            vvar_va,
            vdso_va,
            image: image.to_vec(),
        }),
        ..MmConfig::default()
    }
}

/// Read the host's hardware counter matching the guest vDSO fast path, if wired.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[inline]
fn read_host_counter() -> Option<u64> {
    Some(rvisor_kernel_platform::vdso::x86_64::read_tsc())
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
fn read_host_counter() -> Option<u64> {
    Some(rvisor_kernel_platform::vdso::arm64::read_cntvct_el0())
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[inline]
fn read_host_counter() -> Option<u64> {
    None
}

/// Lock-free seqlock shadow of the published [`VvarData`], shared between
/// [`GuestVdso`] (sole writer) and [`ClockRebase`] (lock-free syscall readers)
/// so vDSO reads and `clock_gettime(2)` serve from the exact same parameters.
///
/// Holds no reference back to [`TaskTables`], avoiding any `Arc` cycle.
struct VvarClock {
    seq: AtomicU32,
    cntvct_base: AtomicU64,
    mono_base_ns: AtomicU64,
    real_base_ns: AtomicU64,
    mult: AtomicU32,
    shift: AtomicU32,
    cntfrq_hz: AtomicU64,
}

/// RAII write guard for [`VvarClock`]'s seqlock.
///
/// While held, [`VvarClock::seq`] is odd so concurrent [`VvarClockSource::now_nanos`]
/// readers spin until [`Self::publish`], [`Self::clear`], or drop completes.
/// Dropping an uncommitted guard (for example while unwinding from a panic) clears
/// the shadow clock and releases the seqlock to an even sequence number so readers
/// never livelock.
#[must_use = "VvarWriteGuard holds the VvarClock seqlock odd until published, cleared, or dropped"]
struct VvarWriteGuard<'a> {
    clock: &'a VvarClock,
    old_seq: u32,
    committed: bool,
}

impl VvarWriteGuard<'_> {
    /// Publish `data` to [`VvarClock`] and release the seqlock.
    fn publish(mut self, data: &VvarData) {
        self.clock
            .cntvct_base
            .store(data.cntvct_base, Ordering::Relaxed);
        self.clock
            .mono_base_ns
            .store(data.mono_base_ns, Ordering::Relaxed);
        self.clock
            .real_base_ns
            .store(data.real_base_ns, Ordering::Relaxed);
        self.clock.mult.store(data.mult, Ordering::Relaxed);
        self.clock.shift.store(data.shift, Ordering::Relaxed);
        self.clock
            .cntfrq_hz
            .store(data.cntfrq_hz, Ordering::Relaxed);
        fence(Ordering::Release);
        self.clock
            .seq
            .store(self.old_seq.wrapping_add(2), Ordering::Release);
        self.committed = true;
    }

    fn clear_inner(&mut self) {
        self.clock.mult.store(0, Ordering::Relaxed);
        self.clock.shift.store(0, Ordering::Relaxed);
        self.clock.cntfrq_hz.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        self.clock
            .seq
            .store(self.old_seq.wrapping_add(2), Ordering::Release);
        self.committed = true;
    }

    /// Clear [`VvarClock`] (falling back to the host clock) and release the seqlock.
    fn clear(mut self) {
        self.clear_inner();
    }
}

impl Drop for VvarWriteGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.clear_inner();
        }
    }
}

impl VvarClock {
    const fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            cntvct_base: AtomicU64::new(0),
            mono_base_ns: AtomicU64::new(0),
            real_base_ns: AtomicU64::new(0),
            mult: AtomicU32::new(0),
            shift: AtomicU32::new(0),
            cntfrq_hz: AtomicU64::new(0),
        }
    }

    /// Enter a seqlock write section, setting `seq` odd with a full memory fence
    /// before any subsequent counter read or guest `vvar` update.
    ///
    /// Callers must serialize writers (in [`GuestVdso`], by holding `self.vvar`).
    fn begin_write(&self) -> VvarWriteGuard<'_> {
        let old_seq = self.seq.load(Ordering::Relaxed);
        debug_assert_eq!(
            old_seq & 1,
            0,
            "VvarClock seqlock must be even before write"
        );
        self.seq.store(old_seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::SeqCst);
        VvarWriteGuard {
            clock: self,
            old_seq,
            committed: false,
        }
    }
}

impl VvarClockSource for VvarClock {
    fn now_nanos(&self, clock: ClockId) -> Option<u64> {
        if clock == ClockId::Boottime {
            return None;
        }
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                core::hint::spin_loop();
                continue;
            }
            let mult = self.mult.load(Ordering::Relaxed);
            let shift = self.shift.load(Ordering::Relaxed);
            let cntfrq_hz = self.cntfrq_hz.load(Ordering::Relaxed);
            if mult == 0 || shift == 0 || shift > 63 || cntfrq_hz == 0 {
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Relaxed) == s1 {
                    return None;
                }
                core::hint::spin_loop();
                continue;
            }
            let counter = read_host_counter()?;
            let cntvct_base = self.cntvct_base.load(Ordering::Relaxed);
            let mono_base_ns = self.mono_base_ns.load(Ordering::Relaxed);
            let real_base_ns = self.real_base_ns.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                let snap = VvarData {
                    seq: s1,
                    _pad0: 0,
                    cntvct_base,
                    mono_base_ns,
                    real_base_ns,
                    mult,
                    shift,
                    cntfrq_hz,
                    clone_generation: 0,
                    mono_clamp_ns: 0,
                };
                return match clock {
                    ClockId::Monotonic | ClockId::MonotonicRaw | ClockId::MonotonicCoarse => {
                        Some(snap.monotonic_at(counter))
                    }
                    ClockId::Realtime | ClockId::RealtimeCoarse => Some(snap.realtime_at(counter)),
                    ClockId::Boottime => None,
                };
            }
            core::hint::spin_loop();
        }
    }
}

/// RAII guard returned by [`GuestVdso::freeze_for_snapshot`].
///
/// Dropping the guard — including while unwinding from a panic — unconditionally
/// thaws and recalibrates the `vvar` page so the sandbox never stays permanently
/// frozen on the syscall fallback path.
#[must_use = "dropping the freeze guard immediately thaws the vvar page"]
pub(crate) struct VdsoFreezeGuard<'a> {
    vdso: &'a GuestVdso,
}

impl VdsoFreezeGuard<'_> {
    /// Explicitly thaw the `vvar` page (equivalent to `drop(self)`).
    #[allow(dead_code)]
    pub(crate) fn thaw(self) {}
}

impl Drop for VdsoFreezeGuard<'_> {
    fn drop(&mut self) {
        self.vdso.thaw();
    }
}

/// Sole writer of one sandbox's `vvar` page plus its recalibration thread.
pub(crate) struct GuestVdso {
    tasks: Arc<TaskTables>,
    fast_path: bool,
    clock: Arc<VvarClock>,
    vvar: Mutex<Option<Page>>,
    stopped: Mutex<bool>,
    wake: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

struct Page {
    vvar: PooledVvar,
    /// Between [`GuestVdso::freeze_for_snapshot`] and [`VdsoFreezeGuard`] drop.
    frozen: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Advance the sandbox's rebased host `CLOCK_MONOTONIC` (and boottime) to at least `floor_ns`.
fn raise_monotonic(rebase: &ClockRebase, floor_ns: u64) {
    let lead = floor_ns.saturating_sub(rebase.host_now_nanos(ClockId::Monotonic));
    if lead > 0 {
        let lead = i64::try_from(lead).unwrap_or(i64::MAX);
        let mut offsets = rebase.offsets();
        offsets.monotonic_offset_ns = offsets.monotonic_offset_ns.saturating_add(lead);
        offsets.boottime_offset_ns = offsets.boottime_offset_ns.saturating_add(lead);
        rebase.set_offsets(offsets);
    }
}

impl GuestVdso {
    /// Take over `mm`'s `vvar` page, calibrate it, and start recalibrating it.
    /// Returns `None` when `mm` maps no vDSO. With `fast_path == false` (the guest's
    /// counter is not the host's) the page is never calibrated, so guest reads trap.
    pub(crate) fn start<P: Platform>(
        mm: &MmManager<P>,
        tasks: Arc<TaskTables>,
        fast_path: bool,
    ) -> Result<Option<Arc<Self>>, WardenError> {
        let Some(slice) = mm.vvar_slice() else {
            return Ok(None);
        };
        let mut vvar = PooledVvar::new(Arc::clone(mm.pool()), slice)
            .map_err(|e| WardenError::Internal(format!("vvar setup failed: {e}")))?;
        let mut seed = [0u8; 4];
        if let Some(host) = try_host() {
            let _ = host.fill_random(&mut seed);
        }
        vvar.updater_mut().seed_seq(u32::from_le_bytes(seed));
        vvar.updater_mut()
            .set_clone_generation(tasks.sandbox_epoch());
        let clock = Arc::new(VvarClock::new());
        let this = Arc::new(Self {
            tasks,
            fast_path,
            clock,
            vvar: Mutex::new(Some(Page {
                vvar,
                frozen: false,
            })),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        });
        this.tasks
            .clock_rebase()
            .set_vdso_clock_source(Arc::clone(&this.clock) as Arc<dyn VvarClockSource>);
        this.calibrate();
        let worker = Arc::clone(&this);
        let handle = thread::Builder::new()
            .name("warden-vvar".into())
            .spawn(move || worker.run())
            .map_err(WardenError::ThreadSpawn)?;
        *lock(&this.thread) = Some(handle);
        Ok(Some(this))
    }

    fn run(&self) {
        let mut stopped = lock(&self.stopped);
        while !*stopped {
            stopped = self
                .wake
                .wait_timeout(stopped, RECALIBRATE_EVERY)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if !*stopped {
                self.calibrate();
            }
        }
    }

    /// Publish the sandbox's current clocks to the guest (fast path on, not frozen).
    /// If the page has to leave the fast path instead, the syscall clock is first
    /// advanced to anything the page can have returned.
    pub(crate) fn calibrate(&self) {
        if !self.fast_path {
            return;
        }
        let rebase = self.tasks.clock_rebase();
        if let Some(page) = lock(&self.vvar).as_mut().filter(|p| !p.frozen) {
            // Hold `VvarClock`'s seqlock odd across the guest `vvar` update so
            // syscall readers cannot observe the old line after `vvar` publishes
            // the new line (or after `fall_back_with` samples its floor).
            // Deadlock-free: `calibrate_with_clocks` only calls `host_now_nanos`,
            // `offsets`, and `set_offsets`, never `ClockRebase::now_nanos`.
            let write_guard = self.clock.begin_write();
            match page.vvar.updater_mut().calibrate_with_clocks(
                || {
                    (
                        rebase.host_now_nanos(ClockId::Monotonic),
                        rebase.host_now_nanos(ClockId::Realtime),
                    )
                },
                |floor| raise_monotonic(rebase, floor),
            ) {
                Ok(data) => write_guard.publish(&data),
                Err(_) => write_guard.clear(),
            }
        }
    }

    /// Before a snapshot: advance the syscall clock to at least anything the vDSO
    /// can have returned, then send guest clock reads to the syscall path until
    /// the returned [`VdsoFreezeGuard`] is dropped, so the clocks the snapshot
    /// saves are never behind a value the guest already read.
    pub(crate) fn freeze_for_snapshot(&self) -> VdsoFreezeGuard<'_> {
        if let Some(page) = lock(&self.vvar).as_mut() {
            let rebase = self.tasks.clock_rebase();
            let write_guard = self.clock.begin_write();
            page.vvar
                .updater_mut()
                .fall_back_from_host(|floor| raise_monotonic(rebase, floor));
            write_guard.clear();
            page.frozen = true;
        }
        VdsoFreezeGuard { vdso: self }
    }

    /// After the snapshot's stop-the-world phase: back to the fast path.
    fn thaw(&self) {
        if let Some(page) = lock(&self.vvar).as_mut() {
            page.frozen = false;
        }
        self.calibrate();
    }

    /// Stop recalibrating and release the `vvar` page reference.
    pub(crate) fn shutdown(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
        let mut page = lock(&self.vvar);
        let write_guard = self.clock.begin_write();
        if let Some(p) = page.as_mut() {
            let rebase = self.tasks.clock_rebase();
            p.vvar
                .updater_mut()
                .fall_back_from_host(|floor| raise_monotonic(rebase, floor));
        }
        write_guard.clear();
        page.take();
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod tests {
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_table::QuiescenceDomain;

    use super::*;

    #[test]
    fn raise_monotonic_moves_the_syscall_clock_up_and_never_down() {
        let _ = crate::runtime::ensure_host_initialized();
        let rebase = ClockRebase::new();
        let floor = rebase.now_nanos(ClockId::Monotonic) + 30_000_000_000;
        raise_monotonic(&rebase, floor);
        assert!(rebase.now_nanos(ClockId::Monotonic) >= floor);
        assert!(rebase.now_nanos(ClockId::Boottime) >= floor);
        let raised = rebase.offsets();
        raise_monotonic(&rebase, floor - 1_000_000_000);
        assert_eq!(rebase.offsets(), raised);
    }

    #[test]
    fn a_frozen_page_stays_on_the_syscall_path_until_thawed() {
        let _ = crate::runtime::ensure_host_initialized();
        let tasks = Arc::new(TaskTables::new(QuiescenceDomain::new()).unwrap());
        let pool = Arc::new(ExtentPool::new());
        let slice = pool.alloc_extent(1).unwrap();
        let vvar = PooledVvar::new(Arc::clone(&pool), slice).unwrap();
        // No recalibration thread: the test makes its calls itself.
        let vdso = GuestVdso {
            tasks: Arc::clone(&tasks),
            fast_path: true,
            clock: Arc::new(VvarClock::new()),
            vvar: Mutex::new(Some(Page {
                vvar,
                frozen: false,
            })),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        };
        let page = |v: &GuestVdso| {
            let mut guard = lock(&v.vvar);
            guard.as_mut().unwrap().vvar.updater_mut().snapshot()
        };
        vdso.calibrate();
        if !page(&vdso).is_calibrated() {
            eprintln!("skipped: this host has no counter for the vDSO fast path");
        } else {
            let guard = vdso.freeze_for_snapshot();
            assert!(!page(&vdso).is_calibrated());
            assert!(
                tasks.clock_rebase().now_nanos(ClockId::Monotonic) >= page(&vdso).mono_clamp_ns
            );
            // The recalibration thread's tick, landing while the snapshot is being taken.
            vdso.calibrate();
            assert!(!page(&vdso).is_calibrated(), "recalibrated while frozen");
            guard.thaw();
            assert!(page(&vdso).is_calibrated());
        }
        vdso.shutdown();
        pool.release_range(slice).unwrap();
        assert_eq!(pool.live_frames(), 0);
    }

    #[test]
    fn freeze_guard_thaws_vvar_on_panic() {
        let _ = crate::runtime::ensure_host_initialized();
        let tasks = Arc::new(TaskTables::new(QuiescenceDomain::new()).unwrap());
        let pool = Arc::new(ExtentPool::new());
        let slice = pool.alloc_extent(1).unwrap();
        let vvar = PooledVvar::new(Arc::clone(&pool), slice).unwrap();
        let vdso = GuestVdso {
            tasks: Arc::clone(&tasks),
            fast_path: true,
            clock: Arc::new(VvarClock::new()),
            vvar: Mutex::new(Some(Page {
                vvar,
                frozen: false,
            })),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        };
        let page = |v: &GuestVdso| {
            let mut guard = lock(&v.vvar);
            guard.as_mut().unwrap().vvar.updater_mut().snapshot()
        };
        vdso.calibrate();
        if !page(&vdso).is_calibrated() {
            eprintln!("skipped: this host has no counter for the vDSO fast path");
        } else {
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = vdso.freeze_for_snapshot();
                assert!(!page(&vdso).is_calibrated());
                panic!("simulated snapshot failure while vvar frozen");
            }));
            assert!(caught.is_err());
            assert!(
                page(&vdso).is_calibrated(),
                "VdsoFreezeGuard::drop must thaw vvar on panic"
            );
        }
        vdso.shutdown();
        pool.release_range(slice).unwrap();
        assert_eq!(pool.live_frames(), 0);
    }

    #[test]
    fn clock_rebase_reads_live_vvar_and_stays_monotonic_across_vdso_and_syscall() {
        let _ = crate::runtime::ensure_host_initialized();
        let tasks = Arc::new(TaskTables::new(QuiescenceDomain::new()).unwrap());
        let pool = Arc::new(ExtentPool::new());
        let slice = pool.alloc_extent(1).unwrap();
        let vvar = PooledVvar::new(Arc::clone(&pool), slice).unwrap();
        let clock = Arc::new(VvarClock::new());
        let vdso = GuestVdso {
            tasks: Arc::clone(&tasks),
            fast_path: true,
            clock: Arc::clone(&clock),
            vvar: Mutex::new(Some(Page {
                vvar,
                frozen: false,
            })),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        };
        assert!(
            tasks
                .clock_rebase()
                .set_vdso_clock_source(Arc::clone(&clock) as Arc<dyn VvarClockSource>)
        );
        let page = |v: &GuestVdso| {
            let mut guard = lock(&v.vvar);
            guard.as_mut().unwrap().vvar.updater_mut().snapshot()
        };
        vdso.calibrate();
        if !page(&vdso).is_calibrated() {
            eprintln!("skipped: this host has no counter for the vDSO fast path");
        } else {
            assert!(clock.now_nanos(ClockId::Monotonic).is_some());
            assert!(clock.now_nanos(ClockId::Realtime).is_some());

            let snap = page(&vdso);
            let mut last_mono = 0u64;
            let mut last_boot = 0u64;
            for _ in 0..1_000 {
                let c = read_host_counter().expect("host counter");
                let vdso_mono = snap.monotonic_at(c);
                assert!(
                    vdso_mono >= last_mono,
                    "vDSO monotonic stepped backwards: {last_mono} -> {vdso_mono}"
                );
                let sys_mono = tasks.now_nanos(ClockId::Monotonic);
                assert!(
                    sys_mono >= vdso_mono,
                    "syscall clock_gettime(CLOCK_MONOTONIC) behind vDSO: {vdso_mono} -> {sys_mono}"
                );
                last_mono = sys_mono;

                let sys_boot = tasks.now_nanos(ClockId::Boottime);
                assert!(
                    sys_boot >= last_boot && sys_boot >= vdso_mono,
                    "syscall clock_gettime(CLOCK_BOOTTIME) stepped backwards: {last_boot} -> {sys_boot}"
                );
                last_boot = sys_boot;

                let vdso_real = snap.realtime_at(read_host_counter().expect("host counter"));
                let sys_real = tasks.now_nanos(ClockId::Realtime);
                assert!(
                    sys_real >= vdso_real,
                    "syscall clock_gettime(CLOCK_REALTIME) behind vDSO: {vdso_real} -> {sys_real}"
                );
            }

            // While frozen, VvarClock returns None and ClockRebase falls back monotonically.
            let guard = vdso.freeze_for_snapshot();
            assert!(clock.now_nanos(ClockId::Monotonic).is_none());
            let frozen_mono = tasks.now_nanos(ClockId::Monotonic);
            assert!(
                frozen_mono >= last_mono,
                "fallback monotonic behind vDSO: {last_mono} -> {frozen_mono}"
            );
            drop(guard);

            // After thaw, VvarClock is live again and still monotonic.
            assert!(clock.now_nanos(ClockId::Monotonic).is_some());
            let thawed_mono = tasks.now_nanos(ClockId::Monotonic);
            assert!(
                thawed_mono >= frozen_mono,
                "post-thaw monotonic behind frozen fallback: {frozen_mono} -> {thawed_mono}"
            );
        }
        vdso.shutdown();
        assert!(clock.now_nanos(ClockId::Monotonic).is_none());
        pool.release_range(slice).unwrap();
        assert_eq!(pool.live_frames(), 0);
    }

    #[test]
    fn vvar_write_guard_clears_and_releases_seqlock_on_panic() {
        let clock = VvarClock::new();
        let initial = VvarData {
            seq: 2,
            _pad0: 0,
            cntvct_base: 0,
            mono_base_ns: 1_000_000_000,
            real_base_ns: 2_000_000_000,
            mult: 1,
            shift: 1,
            cntfrq_hz: 1_000_000_000,
            clone_generation: 0,
            mono_clamp_ns: 1_000_000_000,
        };
        clock.begin_write().publish(&initial);
        assert_eq!(clock.seq.load(Ordering::Acquire) & 1, 0);
        assert!(clock.now_nanos(ClockId::Monotonic).is_some());

        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = clock.begin_write();
            assert_eq!(clock.seq.load(Ordering::Acquire) & 1, 1);
            panic!("simulated panic while holding VvarWriteGuard");
        }));
        assert!(caught.is_err());
        assert_eq!(
            clock.seq.load(Ordering::Acquire) & 1,
            0,
            "VvarWriteGuard::drop must leave seqlock even on panic"
        );
        assert!(
            clock.now_nanos(ClockId::Monotonic).is_none(),
            "VvarWriteGuard::drop must clear VvarClock so readers fall back instead of livelocking"
        );
        assert!(clock.now_nanos(ClockId::Realtime).is_none());
    }

    #[test]
    fn concurrent_calibrate_and_freeze_stay_strictly_monotonic() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicBool;

        let _ = crate::runtime::ensure_host_initialized();
        let tasks = Arc::new(TaskTables::new(QuiescenceDomain::new()).unwrap());
        let pool = Arc::new(ExtentPool::new());
        let slice = pool.alloc_extent(1).unwrap();
        let vvar = PooledVvar::new(Arc::clone(&pool), slice).unwrap();
        let clock = Arc::new(VvarClock::new());
        let vdso = Arc::new(GuestVdso {
            tasks: Arc::clone(&tasks),
            fast_path: true,
            clock: Arc::clone(&clock),
            vvar: Mutex::new(Some(Page {
                vvar,
                frozen: false,
            })),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        });
        assert!(
            tasks
                .clock_rebase()
                .set_vdso_clock_source(Arc::clone(&clock) as Arc<dyn VvarClockSource>)
        );

        let is_calibrated = |v: &GuestVdso| {
            let mut guard = lock(&v.vvar);
            guard
                .as_mut()
                .unwrap()
                .vvar
                .updater_mut()
                .snapshot()
                .is_calibrated()
        };

        vdso.calibrate();
        if !is_calibrated(&vdso) {
            eprintln!("skipped: this host has no counter for the vDSO fast path");
        } else {
            const READERS: usize = 4;
            const WRITER_ITERS: usize = 400;

            let barrier = Arc::new(Barrier::new(READERS + 1));
            let done = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(READERS);

            for _ in 0..READERS {
                let tasks = Arc::clone(&tasks);
                let clock = Arc::clone(&clock);
                let barrier = Arc::clone(&barrier);
                let done = Arc::clone(&done);
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    let mut prev_mono = 0u64;
                    let mut prev_vvar_mono = 0u64;
                    let mut prev_boot = 0u64;
                    let mut reads = 0u64;
                    while !done.load(Ordering::Relaxed) || reads < 10_000 {
                        let mono = tasks.now_nanos(ClockId::Monotonic);
                        assert!(
                            mono >= prev_mono,
                            "ClockRebase::now_nanos(Monotonic) stepped backwards: {prev_mono} -> {mono}"
                        );
                        prev_mono = mono;

                        if let Some(vvar_mono) = clock.now_nanos(ClockId::Monotonic) {
                            assert!(
                                vvar_mono >= prev_vvar_mono,
                                "VvarClock::now_nanos(Monotonic) stepped backwards: {prev_vvar_mono} -> {vvar_mono}"
                            );
                            prev_vvar_mono = vvar_mono;
                        }

                        let boot = tasks.now_nanos(ClockId::Boottime);
                        assert!(
                            boot >= prev_boot,
                            "ClockRebase::now_nanos(Boottime) stepped backwards: {prev_boot} -> {boot}"
                        );
                        prev_boot = boot;

                        reads += 1;
                    }
                }));
            }

            barrier.wait();
            for i in 0..WRITER_ITERS {
                vdso.calibrate();
                if i % 2 == 0 {
                    let guard = vdso.freeze_for_snapshot();
                    thread::yield_now();
                    drop(guard);
                }
            }
            done.store(true, Ordering::Relaxed);

            for h in handles {
                h.join().expect("reader thread panicked");
            }
        }

        vdso.shutdown();
        assert!(clock.now_nanos(ClockId::Monotonic).is_none());
        pool.release_range(slice).unwrap();
        assert_eq!(pool.live_frames(), 0);
    }
}
