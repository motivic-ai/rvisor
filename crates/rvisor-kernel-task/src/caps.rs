//! Per-task capability sets (`capget(2)` / `capset(2)`, `/proc/<pid>/status`).
//!
//! The sandbox runs as root, so a task starts with every capability effective,
//! permitted and in its bounding set. `capset` applies Linux's `cap_capset`
//! rules, and `execve` recomputes the sets the way Linux does for a root caller.

use core::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{Handle, define_atomic_row};

use crate::tables::TaskTables;

/// Highest capability number known to the sandbox (`CAP_CHECKPOINT_RESTORE`).
pub const CAP_LAST_CAP: u32 = 40;
/// Every valid capability bit.
pub const CAP_FULL_SET: u64 = (1u64 << (CAP_LAST_CAP + 1)) - 1;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_NICE: u32 = 23;

define_atomic_row! {
    /// Cross-task readable capability sets of one task (40 bytes).
    #[derive(Debug)]
    pub struct TaskCaps {
        pub effective: AtomicU64,
        pub permitted: AtomicU64,
        pub inheritable: AtomicU64,
        pub bounding: AtomicU64,
        pub ambient: AtomicU64,
    }
}

/// One task's capability sets.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CapSets {
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
    pub bounding: u64,
    pub ambient: u64,
}

impl CapSets {
    /// Initial sets of a root task.
    pub const ROOT: Self = Self {
        effective: CAP_FULL_SET,
        permitted: CAP_FULL_SET,
        inheritable: 0,
        bounding: CAP_FULL_SET,
        ambient: 0,
    };

    /// Linux `cap_capset`: new `effective`/`permitted`/`inheritable` sets or `EPERM`.
    pub fn capset(self, effective: u64, permitted: u64, inheritable: u64) -> Result<Self, Errno> {
        let (effective, permitted, inheritable) = (
            effective & CAP_FULL_SET,
            permitted & CAP_FULL_SET,
            inheritable & CAP_FULL_SET,
        );
        let has_setpcap = self.effective & (1 << CAP_SETPCAP) != 0;
        if !has_setpcap && inheritable & !(self.inheritable | self.permitted) != 0 {
            return Err(Errno::EPERM);
        }
        if inheritable & !(self.inheritable | self.bounding) != 0
            || permitted & !self.permitted != 0
            || effective & !permitted != 0
        {
            return Err(Errno::EPERM);
        }
        Ok(Self {
            effective,
            permitted,
            inheritable,
            bounding: self.bounding,
            ambient: self.ambient & permitted & inheritable,
        })
    }

    /// Returns `true` if `cap` is set in the effective capability mask.
    #[inline]
    pub const fn has_effective(self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && (self.effective & (1u64 << cap)) != 0
    }

    /// Sets after `execve` by root: the file counts as fully privileged.
    pub const fn after_exec(self) -> Self {
        let permitted = self.inheritable | self.bounding;
        Self {
            effective: permitted,
            permitted,
            inheritable: self.inheritable,
            bounding: self.bounding,
            ambient: 0,
        }
    }
}

impl TaskTables {
    /// Capability sets of `task` (all zero for a dead task).
    pub fn caps(&self, task: Handle<Task>) -> CapSets {
        self.task_caps
            .get_guarded(&self.tasks, task)
            .map_or(CapSets::default(), |c| CapSets {
                effective: c.effective.load(Ordering::Acquire),
                permitted: c.permitted.load(Ordering::Acquire),
                inheritable: c.inheritable.load(Ordering::Acquire),
                bounding: c.bounding.load(Ordering::Acquire),
                ambient: c.ambient.load(Ordering::Acquire),
            })
    }

    /// Replace `task`'s capability sets (only the task itself, or its creator, writes them).
    pub fn set_caps(&self, task: Handle<Task>, sets: CapSets) -> Result<(), Errno> {
        let c = self
            .task_caps
            .get_guarded(&self.tasks, task)
            .ok_or(Errno::ESRCH)?;
        c.effective.store(sets.effective, Ordering::Release);
        c.permitted.store(sets.permitted, Ordering::Release);
        c.inheritable.store(sets.inheritable, Ordering::Release);
        c.bounding.store(sets.bounding, Ordering::Release);
        c.ambient.store(sets.ambient, Ordering::Release);
        Ok(())
    }

    /// Recompute `task`'s sets for a successful `execve`.
    pub fn exec_caps(&self, task: Handle<Task>) {
        let _ = self.set_caps(task, self.caps(task).after_exec());
    }
}
