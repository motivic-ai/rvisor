//! Snapshot commit notification and per-job lifecycle hooks.

use std::io;
use std::sync::Arc;

use rvisor_protocol::{
    Attempt, BlobId, JobId, JobRuntime, PlacementEpoch, ProjectId, SnapshotMode, SnapshotParts,
};

use super::{GpuCleanupHook, TlsSignerHook};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SnapshotCommitEvent {
    pub job_id: JobId,
    /// Worker-local monotonically increasing snapshot identifier (`>= 1`),
    /// allocated from a dedicated atomic counter so committed `SnapshotRequest`s
    /// and background passes never collide with wire `correlation_id`s.
    pub snapshot_id: u64,
    pub epoch: PlacementEpoch,
    pub mode: SnapshotMode,
    pub manifest_blob_id: BlobId,
    pub captured_parts: SnapshotParts,
    pub duration_ms: u64,
}

/// Optional callback invoked off the control-plane read loop whenever a snapshot
/// commits cleanly (consumed by storage's `FamilyRegistry` / GC tracking).
pub trait SnapshotCommittedHook: Send + Sync {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent);
}

/// RFC 8446 §4.4.3 server `CertificateVerify` prefix: 64 ASCII spaces + context
/// string `"TLS 1.3, server CertificateVerify\0"`.

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobSpawnContext {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub pid: u32,
    pub uid: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub runtime: JobRuntime,
    pub is_prestarted_pool: bool,
}

/// Composable per-job lifecycle seam invoked by `rvisor-worker`.
///
/// Designed as the single extension point for per-job host setup and teardown:
/// - cgroup v2 isolation (`pids.max`, `memory.max`, `cpu.max`, `cgroup.kill`, issue #464)
/// - pager job registration/unregistration with `SO_PEERCRED` (`pid`, `uid`, issue #469)
/// - `gpuio` device cgroup attachment and cleanup (issue #331)
pub trait JobLifecycleHook: Send + Sync {
    /// Invoked after the job's process exists (whether freshly spawned or acquired
    /// from [`crate::pool::WardenPool`]) and strictly BEFORE `StartColdBoot` /
    /// `StartFromManifest` is sent to the warden.
    ///
    /// Returning `Err` fails startup cleanly: the worker kills and reaps the
    /// process, invokes [`Self::on_exit_committed`] across all hooks for cleanup,
    /// and records the startup failure so an uncapped or unregistered process never
    /// starts guest code.
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()>;

    /// Invoked when a job ends or its exit is committed, on every path that ends a
    /// job (normal exit, startup failure after `after_spawn`, terminate,
    /// self-fence/kill, restart-recovered exit, or abandoned/reaped process).
    ///
    /// Receives the exact `(job_id, attempt, epoch)` placement tuple so a delayed
    /// or repeated teardown for an older placement can never affect a newer live
    /// placement of the same `job_id`.
    ///
    /// Implementations MUST be idempotent: this may be called more than once for
    /// the same placement, or for a placement whose `after_spawn` failed or never ran.
    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch);
}

/// Return the effective UID of the current worker process (inherited by spawned
/// child processes) without `unsafe`, matching Linux `SO_PEERCRED`.
pub(crate) fn current_process_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Combined cross-swath hook bundle held by `WorkerShared`.
#[derive(Clone, Debug)]
pub struct WorkerHooks {
    pub tls_signer: Arc<TlsSignerHook>,
    pub gpu_cleanup: GpuCleanupHook,
}

impl WorkerHooks {
    pub fn default_for_gpu_count(gpu_count: u16) -> Self {
        Self {
            tls_signer: Arc::new(TlsSignerHook::default()),
            gpu_cleanup: GpuCleanupHook::default_for_gpu_count(gpu_count),
        }
    }
}
