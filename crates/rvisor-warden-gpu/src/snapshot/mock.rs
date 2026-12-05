//! Deterministic mocks for end-to-end and fault-injection GPU snapshot testing.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rvisor_kernel_core::{ExtentRun, RegionId};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};
use sha2::{Digest as _, Sha256};

use crate::nvidia::GpuUuid;

use super::{
    CheckpointArtifact, CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError,
    CustomStorageSink, DeviceMappingFault, DeviceRemapping, GpuExtentRef, SandboxProcessControl,
    SnapshotError, TaskInfo,
};

/// Deterministic mock [`SandboxProcessControl`] modeling task tables, pauses,
/// stop-the-world, memory headroom, spill windows, and `SigsegvLock` faults.
#[derive(Clone, Debug)]
pub struct MockSandboxProcessControl {
    tasks: Vec<TaskInfo>,
    paused_tgids: BTreeSet<u32>,
    world_stopped: bool,
    base_limit_bytes: u64,
    headroom_bytes: u64,
    usage_bytes: u64,
    checkpoint_resident_bytes: u64,
    spill_window_bytes: Option<u64>,
    spilled_bytes: u64,
    parked_tasks: BTreeSet<u32>,
    pending_faults: Vec<DeviceMappingFault>,
    pub pause_history: Vec<u32>,
    pub stw_count: usize,
    pub resume_all_count: usize,
}

impl MockSandboxProcessControl {
    pub fn new(base_limit_bytes: u64, initial_usage_bytes: u64) -> Self {
        Self {
            tasks: Vec::new(),
            paused_tgids: BTreeSet::new(),
            world_stopped: false,
            base_limit_bytes,
            headroom_bytes: 0,
            usage_bytes: initial_usage_bytes,
            checkpoint_resident_bytes: 0,
            spill_window_bytes: None,
            spilled_bytes: 0,
            parked_tasks: BTreeSet::new(),
            pending_faults: Vec::new(),
            pause_history: Vec::new(),
            stw_count: 0,
            resume_all_count: 0,
        }
    }

    pub fn set_spill_window(&mut self, window_bytes: Option<u64>) {
        self.spill_window_bytes = window_bytes;
    }

    pub fn add_task(&mut self, task: TaskInfo) {
        self.tasks.push(task);
    }

    pub fn inject_device_fault(&mut self, fault: DeviceMappingFault) {
        self.pending_faults.push(fault);
    }

    pub fn is_process_paused(&self, tgid: u32) -> bool {
        self.world_stopped || self.paused_tgids.contains(&tgid)
    }

    pub const fn is_world_stopped(&self) -> bool {
        self.world_stopped
    }
}

impl SandboxProcessControl for MockSandboxProcessControl {
    fn all_tasks(&self) -> Vec<TaskInfo> {
        self.tasks.clone()
    }

    fn pause_process(&mut self, tgid: u32) -> Result<(), SnapshotError> {
        self.paused_tgids.insert(tgid);
        self.pause_history.push(tgid);
        Ok(())
    }

    fn resume_process(&mut self, tgid: u32) -> Result<(), SnapshotError> {
        self.paused_tgids.remove(&tgid);
        Ok(())
    }

    fn stop_the_world(&mut self) -> Result<(), SnapshotError> {
        self.world_stopped = true;
        self.stw_count += 1;
        Ok(())
    }

    fn resume_all(&mut self) -> Result<(), SnapshotError> {
        self.world_stopped = false;
        self.paused_tgids.clear();
        self.resume_all_count += 1;
        Ok(())
    }

    fn base_memory_limit_bytes(&self) -> u64 {
        self.base_limit_bytes
    }

    fn memory_headroom_bytes(&self) -> u64 {
        self.headroom_bytes
    }

    fn memory_usage_bytes(&self) -> u64 {
        self.usage_bytes
    }

    fn spill_window_bytes(&self) -> Option<u64> {
        self.spill_window_bytes
    }

    fn set_spill_window(&mut self, window_bytes: Option<u64>) {
        self.spill_window_bytes = window_bytes;
    }

    fn spilled_bytes(&self) -> u64 {
        self.spilled_bytes
    }

    fn set_memory_headroom(&mut self, headroom_bytes: u64) {
        self.headroom_bytes = headroom_bytes;
    }

    fn allocate_guest_anonymous_ram(&mut self, bytes: u64) -> Result<(), SnapshotError> {
        let effective_limit = self.base_limit_bytes.saturating_add(self.headroom_bytes);
        let (resident_charge, spill_charge) = match self.spill_window_bytes {
            Some(window) => {
                let remaining_window = window.saturating_sub(self.checkpoint_resident_bytes);
                let resident = bytes.min(remaining_window);
                (resident, bytes.saturating_sub(resident))
            }
            None => (bytes, 0),
        };
        let available = effective_limit.saturating_sub(self.usage_bytes);
        if resident_charge > available {
            return Err(SnapshotError::OutOfMemory {
                requested: resident_charge,
                available,
            });
        }
        self.usage_bytes = self.usage_bytes.saturating_add(resident_charge);
        self.checkpoint_resident_bytes = self
            .checkpoint_resident_bytes
            .saturating_add(resident_charge);
        self.spilled_bytes = self.spilled_bytes.saturating_add(spill_charge);
        Ok(())
    }

    fn free_guest_anonymous_ram(&mut self, bytes: u64) {
        let spill_freed = bytes.min(self.spilled_bytes);
        self.spilled_bytes = self.spilled_bytes.saturating_sub(spill_freed);
        let resident_freed = bytes
            .saturating_sub(spill_freed)
            .min(self.checkpoint_resident_bytes);
        self.checkpoint_resident_bytes = self
            .checkpoint_resident_bytes
            .saturating_sub(resident_freed);
        self.usage_bytes = self.usage_bytes.saturating_sub(resident_freed);
    }

    fn park_faulted_task(&mut self, tid: u32, _fault_addr: u64) {
        self.parked_tasks.insert(tid);
    }

    fn unpark_all_tasks(&mut self) -> Vec<u32> {
        let list: Vec<u32> = self.parked_tasks.iter().copied().collect();
        self.parked_tasks.clear();
        list
    }

    fn parked_tasks(&self) -> Vec<u32> {
        self.parked_tasks.iter().copied().collect()
    }

    fn drain_device_mapping_faults(&mut self) -> Vec<DeviceMappingFault> {
        std::mem::take(&mut self.pending_faults)
    }

    fn report_device_mapping_fault(&mut self, fault: DeviceMappingFault) {
        self.pending_faults.push(fault);
    }
}

/// Per-process simulated state inside [`MockCudaCheckpointDriver`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MockCudaProcessState {
    Running,
    Locked,
    Checkpointed,
    Restored,
}

#[derive(Clone, Debug)]
struct MockCudaProcess {
    state: MockCudaProcessState,
    gpu_uuid: GpuUuid,
    vram_bytes: Vec<u8>,
    restore_thread_tid: Option<u32>,
}

/// Deterministic, realistic mock [`CudaCheckpointDriver`] supporting lock/timeout,
/// VRAM guest-RAM allocation OR [`CustomStorageSink`] streaming, UUID remapping,
/// restore-thread TID reporting, and fault injection.
#[derive(Clone, Debug)]
pub struct MockCudaCheckpointDriver {
    processes: BTreeMap<u32, MockCudaProcess>,
    job_file_ipc_mode: bool,
    pub fail_lock_timeout_tgid: Option<u32>,
    pub fail_teardown_tgid: Option<u32>,
    pub inject_fault_during_checkpoint: Option<DeviceMappingFault>,
    pub inject_fault_during_restore: Option<DeviceMappingFault>,
    pub lock_call_count: usize,
    pub unlock_call_count: usize,
    pub checkpoint_call_count: usize,
    pub restore_call_count: usize,
    pub teardown_call_count: usize,
    pub torn_down_tgids: Vec<u32>,
    pub checkpoint_sequence: Vec<u32>,
    pub applied_remappings: Vec<(u32, GpuUuid, GpuUuid)>,
}

impl Default for MockCudaCheckpointDriver {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MockCudaCheckpointDriver {
    pub fn new(job_file_ipc_mode: bool) -> Self {
        Self {
            processes: BTreeMap::new(),
            job_file_ipc_mode,
            fail_lock_timeout_tgid: None,
            fail_teardown_tgid: None,
            inject_fault_during_checkpoint: None,
            inject_fault_during_restore: None,
            lock_call_count: 0,
            unlock_call_count: 0,
            checkpoint_call_count: 0,
            restore_call_count: 0,
            teardown_call_count: 0,
            torn_down_tgids: Vec::new(),
            checkpoint_sequence: Vec::new(),
            applied_remappings: Vec::new(),
        }
    }

    /// Register a simulated CUDA process holding `vram_payload` on `gpu_uuid`.
    pub fn register_process(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        vram_payload: Vec<u8>,
        restore_thread_tid: Option<u32>,
    ) {
        self.processes.insert(
            tgid,
            MockCudaProcess {
                state: MockCudaProcessState::Running,
                gpu_uuid,
                vram_bytes: vram_payload,
                restore_thread_tid,
            },
        );
    }

    /// Inspect a simulated CUDA process's current lifecycle state.
    pub fn process_state(&self, tgid: u32) -> Option<MockCudaProcessState> {
        self.processes.get(&tgid).map(|p| p.state)
    }

    /// Inspect a simulated CUDA process's active GPU UUID (verifies remapping!).
    pub fn process_gpu_uuid(&self, tgid: u32) -> Option<GpuUuid> {
        self.processes.get(&tgid).map(|p| p.gpu_uuid)
    }

    /// Inspect a simulated CUDA process's live VRAM bytes.
    pub fn process_vram(&self, tgid: u32) -> Option<&[u8]> {
        self.processes.get(&tgid).map(|p| p.vram_bytes.as_slice())
    }
}

impl CudaCheckpointDriver for MockCudaCheckpointDriver {
    fn uses_job_file_ipc(&self) -> bool {
        self.job_file_ipc_mode
    }

    fn lock_process(&mut self, tgid: u32, _timeout: Duration) -> Result<(), CudaDriverError> {
        self.lock_call_count += 1;
        if self.fail_lock_timeout_tgid == Some(tgid) {
            return Err(CudaDriverError::LockTimeout { tgid });
        }
        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::LockFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if proc_entry.state != MockCudaProcessState::Running {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Running",
            });
        }
        proc_entry.state = MockCudaProcessState::Locked;
        Ok(())
    }

    fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        self.unlock_call_count += 1;
        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if !matches!(
            proc_entry.state,
            MockCudaProcessState::Locked | MockCudaProcessState::Restored
        ) {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Locked or Restored",
            });
        }
        proc_entry.state = MockCudaProcessState::Running;
        Ok(())
    }

    fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError> {
        Ok(self.processes.get(&tgid).and_then(|p| p.restore_thread_tid))
    }

    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<CheckpointArtifact, CudaDriverError> {
        self.checkpoint_call_count += 1;
        self.checkpoint_sequence.push(tgid);

        if let Some(fault) = self.inject_fault_during_checkpoint
            && fault.tgid == tgid
        {
            self.inject_fault_during_checkpoint = None;
            process_ctrl.report_device_mapping_fault(fault);
        }

        let proc_entry =
            self.processes
                .get_mut(&tgid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: "unknown CUDA process".into(),
                })?;
        if proc_entry.state != MockCudaProcessState::Locked {
            return Err(CudaDriverError::InvalidState {
                tgid,
                expected: "Locked",
            });
        }

        let vram_len = proc_entry.vram_bytes.len() as u64;
        let gpu_uuid = proc_entry.gpu_uuid;

        match mode {
            CheckpointStorageMode::GuestRam => {
                process_ctrl
                    .allocate_guest_anonymous_ram(vram_len)
                    .map_err(|e| match e {
                        SnapshotError::OutOfMemory {
                            requested,
                            available,
                        } => CudaDriverError::OutOfMemory {
                            tgid,
                            requested,
                            available,
                        },
                        other => CudaDriverError::OperationFailed {
                            tgid,
                            reason: other.to_string(),
                        },
                    })?;

                // Encode `gpu_uuid || vram_bytes` into opaque artifact bytes.
                let mut opaque = Vec::with_capacity(16 + proc_entry.vram_bytes.len());
                opaque.extend_from_slice(gpu_uuid.as_bytes());
                opaque.extend_from_slice(&proc_entry.vram_bytes);

                proc_entry.state = MockCudaProcessState::Checkpointed;
                Ok(CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes: opaque,
                    guest_ram_bytes: vram_len,
                    custom_extents: Vec::new(),
                })
            }
            CheckpointStorageMode::CustomStorage => {
                let sink = custom_sink.ok_or_else(|| {
                    CudaDriverError::StorageError("missing CustomStorageSink".into())
                })?;
                let ext_ref = sink
                    .write_gpu_extent(tgid, gpu_uuid, &proc_entry.vram_bytes)
                    .map_err(|e| CudaDriverError::StorageError(e.to_string()))?;

                // Opaque bytes hold only tiny driver metadata (UUID); bulk VRAM lives in extent ref.
                proc_entry.state = MockCudaProcessState::Checkpointed;
                Ok(CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes: gpu_uuid.as_bytes().to_vec(),
                    guest_ram_bytes: 0,
                    custom_extents: vec![ext_ref],
                })
            }
        }
    }

    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        artifact: &CheckpointArtifact,
        remapping: &DeviceRemapping,
        process_ctrl: &mut dyn SandboxProcessControl,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<(), CudaDriverError> {
        self.restore_call_count += 1;

        if let Some(fault) = self.inject_fault_during_restore
            && fault.tgid == tgid
        {
            self.inject_fault_during_restore = None;
            process_ctrl.report_device_mapping_fault(fault);
        }

        if artifact.opaque_driver_bytes.len() < 16 {
            return Err(CudaDriverError::OperationFailed {
                tgid,
                reason: "corrupted checkpoint artifact".into(),
            });
        }
        let mut old_uuid_bytes = [0u8; 16];
        old_uuid_bytes.copy_from_slice(&artifact.opaque_driver_bytes[0..16]);
        let old_uuid = GpuUuid(old_uuid_bytes);
        let new_uuid =
            remapping
                .map_uuid(old_uuid)
                .ok_or_else(|| CudaDriverError::OperationFailed {
                    tgid,
                    reason: format!("missing UUID remapping for {old_uuid}"),
                })?;

        let vram_bytes = if !artifact.custom_extents.is_empty() {
            let sink = custom_sink.ok_or_else(|| {
                CudaDriverError::StorageError("missing CustomStorageSink for restore".into())
            })?;
            let mut restored = Vec::new();
            for ext_ref in &artifact.custom_extents {
                let chunk = sink
                    .read_gpu_extent(ext_ref)
                    .map_err(|e| CudaDriverError::StorageError(e.to_string()))?;
                restored.extend_from_slice(&chunk);
            }
            restored
        } else {
            artifact.opaque_driver_bytes[16..].to_vec()
        };

        let existing_restore_tid = self.processes.get(&tgid).and_then(|p| p.restore_thread_tid);
        self.processes.insert(
            tgid,
            MockCudaProcess {
                state: MockCudaProcessState::Restored,
                gpu_uuid: new_uuid,
                vram_bytes,
                restore_thread_tid: existing_restore_tid,
            },
        );
        self.applied_remappings.push((tgid, old_uuid, new_uuid));
        Ok(())
    }

    fn teardown_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        self.teardown_call_count += 1;
        if self.fail_teardown_tgid == Some(tgid) {
            return Err(CudaDriverError::OperationFailed {
                tgid,
                reason: "injected teardown failure".into(),
            });
        }
        self.processes.remove(&tgid);
        self.torn_down_tgids.push(tgid);
        Ok(())
    }
}

/// In-memory [`CustomStorageSink`] generating content-addressed SHA-256 [`BlobId`]s
/// with [`BlobClass::Data`].
#[derive(Clone, Debug)]
pub struct InMemoryCustomStorageSink {
    next_backing_id: u64,
    helper_overhead_bytes: u64,
    blobs: BTreeMap<BlobId, Vec<u8>>,
}

impl Default for InMemoryCustomStorageSink {
    fn default() -> Self {
        Self::new(64 * 1024 * 1024)
    }
}

impl InMemoryCustomStorageSink {
    pub fn new(helper_overhead_bytes: u64) -> Self {
        Self {
            next_backing_id: 1,
            helper_overhead_bytes,
            blobs: BTreeMap::new(),
        }
    }

    pub fn stored_blob_count(&self) -> usize {
        self.blobs.len()
    }

    pub fn total_stored_bytes(&self) -> u64 {
        self.blobs.values().map(|v| v.len() as u64).sum()
    }
}

impl CustomStorageSink for InMemoryCustomStorageSink {
    fn write_gpu_extent(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        data: &[u8],
    ) -> Result<GpuExtentRef, SnapshotError> {
        let digest = sha256_digest(data);
        let blob_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            digest,
        );
        let backing_id = self.next_backing_id;
        self.next_backing_id += 1;
        self.blobs.entry(blob_id).or_insert_with(|| data.to_vec());

        Ok(GpuExtentRef {
            blob_id,
            extent: ExtentRun {
                region: RegionId(backing_id),
                offset: 0,
                len: data.len() as u64,
            },
            gpu_uuid,
            tgid,
            byte_len: data.len() as u64,
        })
    }

    fn read_gpu_extent(&self, extent_ref: &GpuExtentRef) -> Result<Vec<u8>, SnapshotError> {
        self.blobs.get(&extent_ref.blob_id).cloned().ok_or_else(|| {
            SnapshotError::Driver(CudaDriverError::StorageError(
                "GPU checkpoint blob missing from custom storage sink".into(),
            ))
        })
    }

    fn helper_context_overhead_bytes(&self) -> u64 {
        self.helper_overhead_bytes
    }
}

/// Compute SHA-256 digest for content-addressed GPU extent blobs.
fn sha256_digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}
