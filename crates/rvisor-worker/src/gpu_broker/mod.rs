#![forbid(unsafe_code)]

//! Confined, unprivileged `rvisor-warden-gpuio` broker lifecycle management (Issue `#331`).
//!
//! For each GPU-enabled sandbox:
//! 1. Reads host GPU inventory via [`rvisor_warden_gpu::inventory::host_gpu_inventory`].
//! 2. Refuses placement if `broker_uid == 0` (root can escape the device cgroup or detach the
//!    BPF program), if `slots` is empty, or if any requested GPU appears in `inventory.gpu_errors`.
//! 3. Computes the exact character device allowlist (`DeviceRule::char(major, minor,
//!    ACCESS_READ | ACCESS_WRITE)`) from `inventory.nvidia.broker_nodes(slots)`.
//! 4. Creates a dedicated device cgroup (`gpuio-<shard>-<seq>`) under `cgroup_parent` and refuses
//!    placement if cgroup creation fails.
//! 5. Spawns `rvisor-worker --personality gpuio` under the non-root `broker_uid`/`broker_gid`
//!    confined inside that device cgroup and waits for its `READY` line before returning.
//! 6. Atomically persists the broker's `(job_id, cgroup_path, socket_path, pid)` under
//!    `state_dir` so job cleanup and post-restart orphan reconciliation can always `adopt -> kill
//!    -> reap -> remove` the cgroup and remove stale sockets.
//! 7. Builds [`WardenGpuFlags`] matching `rvisor-warden`'s exact `#489` CLI contract
//!    (`--gpu-broker`, `--nvidia-driver`, repeatable `--nvidia-gpu`).

mod lifecycle;
mod reconcile;
mod types;

use std::collections::HashMap;
use std::fmt;
use std::process::Child;
use std::sync::{Arc, Mutex};

use rvisor_protocol::JobId;

pub use lifecycle::{format_nvidia_gpu_spec, resolve_nvidia_driver_profile};
pub use reconcile::is_broker_alive;
#[cfg(target_os = "linux")]
pub use types::DeviceCgroup;
pub use types::{
    ACCESS_MKNOD, ACCESS_READ, ACCESS_WRITE, AdoptedGpuBroker, BrokerAdoptionReport,
    DEFAULT_BROKER_READY_TIMEOUT, DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule,
    GpuBrokerConfig, GpuBrokerError, GpuBrokerHandle, LinuxDeviceCgroupFactory,
    OrphanCleanupOutcome, PersistedGpuBrokerRecord, WardenGpuFlags,
};

/// Manages per-sandbox confined, unprivileged `rvisor-warden-gpuio` broker processes.
pub struct GpuBrokerManager {
    config: GpuBrokerConfig,
    cgroup_factory: Arc<dyn DeviceCgroupFactory>,
    active_children: Mutex<HashMap<JobId, Child>>,
}

impl fmt::Debug for GpuBrokerManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_count = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("GpuBrokerManager")
            .field("config", &self.config)
            .field("cgroup_factory", &self.cgroup_factory)
            .field("active_children", &active_count)
            .finish()
    }
}

impl GpuBrokerManager {
    /// Create a production manager using [`LinuxDeviceCgroupFactory`].
    pub fn new(config: GpuBrokerConfig) -> Self {
        Self::with_cgroup_factory(config, Arc::new(LinuxDeviceCgroupFactory))
    }

    /// Create a manager with an injected [`DeviceCgroupFactory`] (for testing without root/BPF).
    pub fn with_cgroup_factory(
        config: GpuBrokerConfig,
        cgroup_factory: Arc<dyn DeviceCgroupFactory>,
    ) -> Self {
        Self {
            config,
            cgroup_factory,
            active_children: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &GpuBrokerConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests;
