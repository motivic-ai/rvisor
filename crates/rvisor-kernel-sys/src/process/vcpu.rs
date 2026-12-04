//! Task-to-vCPU registry and PTY signal kick adapter.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_core::{Platform, VcpuId};
use rvisor_kernel_fs::{PtySignalEvent, PtySignalSink};
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::TaskTables;

/// Task to vCPU map used to kick guests out of [`Platform::run`].
pub struct VcpuRegistry {
    platform: Arc<dyn Platform>,
    vcpus: Mutex<HashMap<Handle<Task>, VcpuId>>,
}

impl VcpuRegistry {
    pub fn new(platform: Arc<dyn Platform>) -> Arc<Self> {
        Arc::new(Self {
            platform,
            vcpus: Mutex::new(HashMap::new()),
        })
    }

    pub fn insert(&self, task: Handle<Task>, vcpu: VcpuId) {
        self.lock().insert(task, vcpu);
    }

    pub fn remove(&self, task: Handle<Task>) {
        self.lock().remove(&task);
    }

    pub fn vcpu_of(&self, task: Handle<Task>) -> Option<VcpuId> {
        self.lock().get(&task).copied()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn kick_task(&self, task: Handle<Task>) {
        if let Some(vcpu) = self.vcpu_of(task) {
            let _ = self.platform.kick(vcpu);
        }
    }

    pub fn kick_thread_group(&self, tasks: &TaskTables, tg: Handle<ThreadGroup>) {
        for t in tasks.thread_group_tasks(tg).unwrap_or_default() {
            self.kick_task(t);
        }
    }

    pub fn kick_all(&self) {
        let vcpus: Vec<VcpuId> = self.lock().values().copied().collect();
        for v in vcpus {
            let _ = self.platform.kick(v);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Handle<Task>, VcpuId>> {
        self.vcpus.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A terminal queued a signal: kick the vCPUs so tasks running guest code take it.
pub(super) struct PtyKick(pub(super) Weak<VcpuRegistry>);

impl PtySignalSink for PtyKick {
    fn on_signal(&self, _event: PtySignalEvent) {
        if let Some(vcpus) = self.0.upgrade() {
            vcpus.kick_all();
        }
    }
}
