//! Host GPU inventory probing, scrub adapter setup, and restart reconciliation.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rvisor_protocol::JobId;

use crate::gpu_broker::GpuBrokerManager;
use crate::hooks::{
    CommandGpuScrubber, DefaultHostGpuHealthChecker, DefaultHostGpuScrubber, GpuCleanupHook,
    PersistedGpuScrubAdapter,
};

use super::state::WorkerState;

pub(super) fn reconcile_gpu_jobs(
    broker: Option<&GpuBrokerManager>,
    reattached_jobs: &HashSet<JobId>,
    worker_state: &mut WorkerState,
) -> io::Result<HashSet<JobId>> {
    let mut recovered = HashSet::new();
    let recovery = broker.map_or(Ok(()), |manager| {
        manager.reconcile_into(reattached_jobs, &mut recovered)
    });
    for id in &recovered {
        if let Some(job) = worker_state.sandboxes.get_mut(id) {
            job.has_gpu = true;
        }
    }
    recovery.map(|()| recovered)
}

pub(super) fn advertised_gpus(
    inventory: &rvisor_warden_gpu::inventory::HostGpuInventory,
    enabled: bool,
) -> (u16, Vec<rvisor_protocol::GpuSlotClass>) {
    if !enabled {
        return (0, Vec::new());
    }
    let classes = crate::probe::probe_gpu_classes_from_inventory(inventory);
    let count = if classes.is_empty() {
        inventory.nvidia.as_ref().map_or(0, |nv| {
            u16::try_from(nv.assignable_slots().len()).unwrap_or(u16::MAX)
        })
    } else {
        classes.iter().fold(0u16, |n, c| n.saturating_add(c.count))
    };
    (count, classes)
}

pub(super) fn host_gpu_inventory(
    root: &Path,
    log: &mut impl Write,
) -> rvisor_warden_gpu::inventory::HostGpuInventory {
    let inv = match rvisor_warden_gpu::inventory::host_gpu_inventory(root) {
        Ok(inv) => inv,
        Err(err) => {
            let _ = writeln!(
                log,
                "rvisor-worker: GPU inventory: {err}; no GPU job is served until the worker is restarted"
            );
            return Default::default();
        }
    };
    let Some(nv) = &inv.nvidia else {
        return inv;
    };
    let unreadable = nv
        .gpu_errors
        .iter()
        .map(|card| (&card.bus_location, card.error.as_str()));
    let unnamed = nv
        .gpus
        .iter()
        .filter(|gpu| !gpu.excluded && gpu.uuid.is_none())
        .map(|gpu| (&gpu.bus_location, "no usable `GPU UUID`"));
    for (card, error) in unreadable.chain(unnamed) {
        let _ = writeln!(
            log,
            "rvisor-worker: GPU inventory: card {card}: {error}; it serves no job until the worker is restarted"
        );
    }
    inv
}

/// The slots of a fresh inventory after the driver query. The scrub thread reads them: the
/// query opens every card, which can take seconds a card, and the worker's start does not wait.
pub(super) fn queried_gpu_slots(
    root: &Path,
    log: &mut impl Write,
) -> Vec<rvisor_warden_gpu::scrub::GpuSlotKey> {
    let Ok(Some(mut nv)) =
        rvisor_warden_gpu::inventory::host_gpu_inventory(root).map(|inv| inv.nvidia)
    else {
        return Vec::new();
    };
    if let Err(err) = nv.populate_driver_details() {
        let _ = writeln!(
            log,
            "rvisor-worker: GPU driver query: {err}; slots are those procfs alone gives"
        );
    }
    nv.assignable_slots()
}

pub(super) fn open_host_gpu_cleanup(
    slots: Vec<rvisor_warden_gpu::scrub::GpuSlotKey>,
    broker_root: Option<&Path>,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    open_host_gpu_cleanup_with_log(
        slots,
        broker_root,
        broker_configured,
        mark_dir,
        command,
        recovery,
        &mut io::stderr(),
    )
}

pub(super) fn open_host_gpu_cleanup_with_log(
    slots: Vec<rvisor_warden_gpu::scrub::GpuSlotKey>,
    broker_root: Option<&Path>,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
    log: &mut impl Write,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    if slots.is_empty() && !broker_configured && command.is_none() {
        return Ok((GpuCleanupHook::default_for_gpu_count(0), None));
    }
    if slots.is_empty() {
        let _ = writeln!(log, "rvisor-worker: GPU slots at start: none found");
    } else {
        let listed: Vec<String> = slots.iter().map(|s| format!("{s:?}")).collect();
        let _ = writeln!(
            log,
            "rvisor-worker: GPU slots at start: {} ({})",
            slots.len(),
            listed.join(", ")
        );
    }
    let root = broker_root.unwrap_or(Path::new("/")).to_path_buf();
    let stop = command.as_ref().map(|cmd| cmd.stop.clone());
    let adapter = Arc::new(match command {
        Some(cmd) => PersistedGpuScrubAdapter::open_for_worker(
            slots,
            mark_dir,
            Box::new(cmd.clone()),
            Box::new(cmd),
        ),
        None => PersistedGpuScrubAdapter::open_for_worker(
            slots,
            mark_dir,
            Box::new(DefaultHostGpuScrubber),
            Box::new(DefaultHostGpuHealthChecker),
        ),
    });
    adapter.recover(recovery);
    let queried = move || queried_gpu_slots(&root, &mut io::stderr());
    let thread = stop
        .map(|stop| adapter.start_scrubbing(stop, queried))
        .transpose()?;
    Ok((
        GpuCleanupHook::with_persisted_adapter(adapter, None),
        thread,
    ))
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn open_host_gpu_cleanup_from_root_with_log(
    root: &Path,
    broker_configured: bool,
    mark_dir: PathBuf,
    command: Option<CommandGpuScrubber>,
    recovery: io::Result<HashSet<JobId>>,
    log: &mut impl Write,
) -> io::Result<(GpuCleanupHook, Option<crate::hooks::ScrubThread>)> {
    let inventory = host_gpu_inventory(root, log);
    let slots = inventory
        .nvidia
        .as_ref()
        .map(|nv| nv.assignable_slots())
        .unwrap_or_default();
    open_host_gpu_cleanup_with_log(
        slots,
        Some(root),
        broker_configured,
        mark_dir,
        command,
        recovery,
        log,
    )
}
