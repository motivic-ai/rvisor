//! Guest vDSO wiring: maps the host's vDSO into every guest address space and
//! keeps its `vvar` page calibrated against the sandbox's rebased clocks
//! (`TaskTables::clock_rebase`, the same clocks `clock_gettime(2)` serves).
//!
//! The `vvar` page is not part of a snapshot (it is an immutable kernel mapping);
//! a restored or cloned sandbox gets a fresh page calibrated against its restored
//! clocks before its first instruction, so no source-host counter value is ever
//! applied on the destination.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_core::{Platform, try_host};
use rvisor_kernel_mm::{MmConfig, MmManager, VdsoConfig};
use rvisor_kernel_platform::{PooledVvar, guest_vdso_for_host};
use rvisor_kernel_task::{ClockId, TaskTables};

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

/// Sole writer of one sandbox's `vvar` page plus its recalibration thread.
pub(crate) struct GuestVdso {
    tasks: Arc<TaskTables>,
    fast_path: bool,
    vvar: Mutex<Option<PooledVvar>>,
    stopped: Mutex<bool>,
    wake: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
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
        let this = Arc::new(Self {
            tasks,
            fast_path,
            vvar: Mutex::new(Some(vvar)),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
            thread: Mutex::new(None),
        });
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

    /// Publish the sandbox's current clocks to the guest (fast path on).
    pub(crate) fn calibrate(&self) {
        if !self.fast_path {
            return;
        }
        let rebase = self.tasks.clock_rebase();
        if let Some(vvar) = lock(&self.vvar).as_mut() {
            let _ = vvar.updater_mut().calibrate_with_clocks(|| {
                (
                    rebase.now_nanos(ClockId::Monotonic),
                    rebase.now_nanos(ClockId::Realtime),
                )
            });
        }
    }

    /// Before a snapshot: advance the syscall clock to at least anything the vDSO
    /// can have returned, then send guest clock reads to the syscall path until the
    /// next [`Self::calibrate`], so the clocks the snapshot saves are never behind a
    /// value the guest already read.
    pub(crate) fn freeze_for_snapshot(&self) {
        let mut guard = lock(&self.vvar);
        let Some(vvar) = guard.as_mut() else {
            return;
        };
        let updater = vvar.updater_mut();
        let rebase = self.tasks.clock_rebase();
        let syscall_now = rebase.now_nanos(ClockId::Monotonic);
        if let Some(vdso_now) = updater.monotonic_now() {
            let lead = vdso_now.saturating_add(1).saturating_sub(syscall_now);
            if lead > 0 {
                let lead = i64::try_from(lead).unwrap_or(i64::MAX);
                let mut offsets = rebase.offsets();
                offsets.monotonic_offset_ns = offsets.monotonic_offset_ns.saturating_add(lead);
                offsets.boottime_offset_ns = offsets.boottime_offset_ns.saturating_add(lead);
                rebase.set_offsets(offsets);
            }
        }
        updater.set_fallback_required();
    }

    /// Stop recalibrating and release the `vvar` page reference.
    pub(crate) fn shutdown(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
        lock(&self.vvar).take();
    }
}
