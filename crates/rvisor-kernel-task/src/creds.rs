//! Per-task Linux UID/GID credentials and supplementary groups.

use core::sync::atomic::{AtomicU32, Ordering};

use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{
    Handle, PrivateOwner, RegisteredThread, define_atomic_row, define_plain,
};

use crate::tables::TaskTables;

/// Linux `NGROUPS_MAX` upper bound on supplementary group IDs per task.
pub const NGROUPS_MAX: usize = 65536;

define_plain! {
    /// Per-task real, effective, saved-set, and filesystem UIDs/GIDs (32 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct TaskCredentials {
        pub ruid: u32,
        pub euid: u32,
        pub suid: u32,
        pub fsuid: u32,
        pub rgid: u32,
        pub egid: u32,
        pub sgid: u32,
        pub fsgid: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<TaskCredentials>() == 32);
};

impl TaskCredentials {
    /// Root credentials (all UIDs and GIDs are `0`).
    pub const ROOT: Self = Self {
        ruid: 0,
        euid: 0,
        suid: 0,
        fsuid: 0,
        rgid: 0,
        egid: 0,
        sgid: 0,
        fsgid: 0,
    };

    /// Construct credentials with all four UIDs set to `uid` and all four GIDs set to `gid`.
    #[inline]
    pub const fn from_uid_gid(uid: u32, gid: u32) -> Self {
        Self {
            ruid: uid,
            euid: uid,
            suid: uid,
            fsuid: uid,
            rgid: gid,
            egid: gid,
            sgid: gid,
            fsgid: gid,
        }
    }

    /// Returns `true` iff every UID and GID is `0` (default root identity).
    #[inline]
    pub const fn is_root(self) -> bool {
        self.ruid == 0
            && self.euid == 0
            && self.suid == 0
            && self.fsuid == 0
            && self.rgid == 0
            && self.egid == 0
            && self.sgid == 0
            && self.fsgid == 0
    }
}

define_atomic_row! {
    /// Cross-task readable UID/GID credential row of one task (32 bytes).
    #[derive(Debug)]
    pub struct TaskCredsRow {
        pub ruid: AtomicU32,
        pub euid: AtomicU32,
        pub suid: AtomicU32,
        pub fsuid: AtomicU32,
        pub rgid: AtomicU32,
        pub egid: AtomicU32,
        pub sgid: AtomicU32,
        pub fsgid: AtomicU32,
    }
}

impl TaskCredsRow {
    #[inline]
    pub(crate) fn load(&self) -> TaskCredentials {
        TaskCredentials {
            ruid: self.ruid.load(Ordering::Acquire),
            euid: self.euid.load(Ordering::Acquire),
            suid: self.suid.load(Ordering::Acquire),
            fsuid: self.fsuid.load(Ordering::Acquire),
            rgid: self.rgid.load(Ordering::Acquire),
            egid: self.egid.load(Ordering::Acquire),
            sgid: self.sgid.load(Ordering::Acquire),
            fsgid: self.fsgid.load(Ordering::Acquire),
        }
    }

    #[inline]
    pub(crate) fn store(&self, creds: TaskCredentials, ordering: Ordering) {
        self.ruid.store(creds.ruid, ordering);
        self.euid.store(creds.euid, ordering);
        self.suid.store(creds.suid, ordering);
        self.fsuid.store(creds.fsuid, ordering);
        self.rgid.store(creds.rgid, ordering);
        self.egid.store(creds.egid, ordering);
        self.sgid.store(creds.sgid, ordering);
        self.fsgid.store(creds.fsgid, ordering);
    }
}

impl TaskTables {
    /// Read the calling task's credentials via its private owner handle.
    #[inline]
    pub fn task_credentials(&self, owner: &PrivateOwner<Task>) -> TaskCredentials {
        self.task_creds
            .get_guarded(&self.tasks, owner.handle())
            .map_or(TaskCredentials::ROOT, TaskCredsRow::load)
    }

    /// Read any live task's credentials by handle (for `/proc/<pid>/status` and `SO_PEERCRED`).
    #[inline]
    pub fn task_credentials_by_handle(
        &self,
        _thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Option<TaskCredentials> {
        self.task_creds
            .get_guarded(&self.tasks, task)
            .map(TaskCredsRow::load)
    }

    /// Update the calling task's credentials.
    #[inline]
    pub fn set_task_credentials(&self, owner: &mut PrivateOwner<Task>, creds: TaskCredentials) {
        self.set_task_credentials_by_handle(owner.handle(), creds);
    }

    #[inline]
    pub(crate) fn set_task_credentials_by_handle(
        &self,
        task: Handle<Task>,
        creds: TaskCredentials,
    ) {
        if let Some(row) = self.task_creds.get_guarded(&self.tasks, task) {
            row.store(creds, Ordering::Release);
        }
    }

    /// Return a copy of `task`'s supplementary group IDs (empty when absent).
    pub fn task_groups(&self, task: Handle<Task>) -> Vec<u32> {
        self.task_groups
            .read()
            .unwrap()
            .get(&task)
            .cloned()
            .unwrap_or_default()
    }

    /// Replace the calling task's supplementary group IDs.
    ///
    /// Empty lists remove the map entry so tasks without supplementary groups
    /// keep zero overhead.
    pub fn set_task_groups(&self, owner: &mut PrivateOwner<Task>, groups: Vec<u32>) {
        self.set_task_groups_by_handle(owner.handle(), groups);
    }

    pub(crate) fn set_task_groups_by_handle(&self, task: Handle<Task>, mut groups: Vec<u32>) {
        if groups.len() > NGROUPS_MAX {
            groups.truncate(NGROUPS_MAX);
        }
        if groups.is_empty() {
            self.clear_task_groups(task);
        } else {
            self.task_groups.write().unwrap().insert(task, groups);
        }
    }

    /// Remove any supplementary groups stored for `task` on exit or teardown.
    pub(crate) fn clear_task_groups(&self, task: Handle<Task>) {
        if !self.task_groups.read().unwrap().contains_key(&task) {
            return;
        }
        self.task_groups.write().unwrap().remove(&task);
    }

    /// Number of tasks with non-empty supplementary group lists (for leak tests).
    #[doc(hidden)]
    pub fn task_groups_entry_count(&self) -> usize {
        self.task_groups.read().unwrap().len()
    }
}
