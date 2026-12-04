//! Per-task identity (`comm`, `pdeathsig`) and per-thread-group resource state
//! (`rlimit`s, dumpable flag) backing `prctl(2)`, `prlimit64(2)` and friends.
//!
//! `comm` and `pdeathsig` live in a lock-free atomic column so other tasks
//! (`/proc/<pid>/comm`, parent-death delivery) can read them without owning the
//! task's private row. Resource limits and the dumpable flag are process-wide
//! and live under the thread group's `LockLevel::ThreadGroupSignal` lock; a new
//! process inherits its parent's copy.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, define_atomic_row, define_plain};

use crate::tables::TaskTables;

pub const RLIMIT_CPU: u32 = 0;
pub const RLIMIT_FSIZE: u32 = 1;
pub const RLIMIT_DATA: u32 = 2;
pub const RLIMIT_STACK: u32 = 3;
pub const RLIMIT_CORE: u32 = 4;
pub const RLIMIT_RSS: u32 = 5;
pub const RLIMIT_NPROC: u32 = 6;
pub const RLIMIT_NOFILE: u32 = 7;
pub const RLIMIT_MEMLOCK: u32 = 8;
pub const RLIMIT_AS: u32 = 9;
pub const RLIMIT_LOCKS: u32 = 10;
pub const RLIMIT_SIGPENDING: u32 = 11;
pub const RLIMIT_MSGQUEUE: u32 = 12;
pub const RLIMIT_NICE: u32 = 13;
pub const RLIMIT_RTPRIO: u32 = 14;
pub const RLIMIT_RTTIME: u32 = 15;
pub const RLIM_NLIMITS: usize = 16;
pub const RLIM_INFINITY: u64 = u64::MAX;

/// Linux `fs.nr_open` default: the ceiling for `RLIMIT_NOFILE`.
pub const NR_OPEN_MAX: u64 = 1 << 20;

/// Absolute upper bound on `fs.nr_open` (`SparseRadixArray` 16M capacity).
pub const NR_OPEN_HARD_MAX: u64 = 16_777_216;

/// `SUID_DUMP_USER`, the initial `PR_GET_DUMPABLE` value.
pub const SUID_DUMP_USER: u32 = 1;

/// Length of a task's `comm` including its terminating NUL (`TASK_COMM_LEN`).
pub const TASK_COMM_LEN: usize = 16;

define_plain! {
    /// Linux `struct rlimit` (16 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct RLimit {
        pub cur: u64,
        pub max: u64,
    }
}

/// Bit in [`GroupResources::flags`] set once the process has called `execve(2)`.
pub const GROUP_FLAG_DID_EXEC: u32 = 1 << 0;

/// Bit in [`TaskIdentity::flags`] set once `prctl(PR_SET_NO_NEW_PRIVS, 1)` is called.
pub const TASK_FLAG_NO_NEW_PRIVS: u32 = 1 << 0;

define_plain! {
    /// Process-wide resource state guarded by `LockLevel::ThreadGroupSignal` (264 bytes).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct GroupResources {
        pub limits: [RLimit; RLIM_NLIMITS],
        pub dumpable: u32,
        /// Bitmask of `GROUP_FLAG_*` (e.g. `GROUP_FLAG_DID_EXEC`).
        pub flags: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<GroupResources>() == 264);
};

impl GroupResources {
    /// Linux `INIT_RLIMITS` (`include/asm-generic/resource.h`), matching gVisor's defaults.
    pub const fn linux_default() -> Self {
        const INF: RLimit = RLimit {
            cur: RLIM_INFINITY,
            max: RLIM_INFINITY,
        };
        const fn lim(cur: u64, max: u64) -> RLimit {
            RLimit { cur, max }
        }
        let nproc = (crate::futex::FUTEX_TID_MASK / 2) as u64;
        Self {
            limits: [
                INF,                                 // CPU
                INF,                                 // FSIZE
                INF,                                 // DATA
                lim(8 * 1024 * 1024, RLIM_INFINITY), // STACK
                lim(0, RLIM_INFINITY),               // CORE
                INF,                                 // RSS
                lim(nproc, nproc),                   // NPROC
                lim(1024, 4096),                     // NOFILE
                lim(64 * 1024, 64 * 1024),           // MEMLOCK
                INF,                                 // AS
                INF,                                 // LOCKS
                lim(0, 0),                           // SIGPENDING
                lim(819_200, 819_200),               // MSGQUEUE
                lim(0, 0),                           // NICE
                lim(0, 0),                           // RTPRIO
                INF,                                 // RTTIME
            ],
            dumpable: SUID_DUMP_USER,
            flags: 0,
        }
    }
}

define_atomic_row! {
    /// Cross-task readable per-task identity (32 bytes).
    #[derive(Debug)]
    pub struct TaskIdentity {
        pub comm_lo: AtomicU64,
        pub comm_hi: AtomicU64,
        pub pdeathsig: AtomicU32,
        /// Bitmask of `TASK_FLAG_*` (e.g. `TASK_FLAG_NO_NEW_PRIVS`).
        pub flags: AtomicU32,
        /// Per-task CPU affinity bitmask (`sched_setaffinity`/`sched_getaffinity`);
        /// `0` means default (all online CPUs).
        pub cpu_affinity: AtomicU64,
    }
}

impl TaskTables {
    /// Read `resource`'s limit for thread group `tg` (`getrlimit` / `prlimit64`).
    pub fn rlimit(&self, tg: Handle<ThreadGroup>, resource: u32) -> Result<RLimit, Errno> {
        let idx = resource_index(resource)?;
        let guard = self
            .tg_signal_lock
            .read(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        Ok(guard.read(&self.tg_resources).limits[idx])
    }

    /// Read all `RLIM_NLIMITS` resource limits for thread group `tg`.
    pub fn all_rlimits(&self, tg: Handle<ThreadGroup>) -> Result<[RLimit; RLIM_NLIMITS], Errno> {
        let guard = self
            .tg_signal_lock
            .read(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        Ok(guard.read(&self.tg_resources).limits)
    }

    /// Replace `resource`'s limit for `tg`, returning the previous value.
    ///
    /// The sandbox runs with a fixed root identity (`CAP_SYS_RESOURCE`), so raising
    /// the hard limit is allowed; `cur > max` is `EINVAL` and an `RLIMIT_NOFILE`
    /// above `fs.nr_open` is `EPERM`, as on Linux.
    pub fn set_rlimit(
        &self,
        tg: Handle<ThreadGroup>,
        resource: u32,
        new: RLimit,
    ) -> Result<RLimit, Errno> {
        self.set_rlimit_with_nr_open(tg, resource, new, NR_OPEN_MAX)
    }

    /// Replace `resource`'s limit for `tg` using an explicit `fs.nr_open` ceiling for
    /// `RLIMIT_NOFILE`, returning the previous value.
    pub fn set_rlimit_with_nr_open(
        &self,
        tg: Handle<ThreadGroup>,
        resource: u32,
        new: RLimit,
        nr_open: u64,
    ) -> Result<RLimit, Errno> {
        let idx = resource_index(resource)?;
        if new.cur > new.max {
            return Err(Errno::EINVAL);
        }
        if resource == RLIMIT_NOFILE && new.max > nr_open {
            return Err(Errno::EPERM);
        }
        let mut guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        let res = guard.write(&self.tg_resources);
        let old = res.limits[idx];
        res.limits[idx] = new;
        Ok(old)
    }

    /// `PR_GET_DUMPABLE` for `tg`.
    pub fn dumpable(&self, tg: Handle<ThreadGroup>) -> Result<u32, Errno> {
        let guard = self
            .tg_signal_lock
            .read(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        Ok(guard.read(&self.tg_resources).dumpable)
    }

    /// `PR_SET_DUMPABLE` for `tg` (`0` or `1`; anything else is `EINVAL`).
    pub fn set_dumpable(&self, tg: Handle<ThreadGroup>, value: u32) -> Result<(), Errno> {
        if value > SUID_DUMP_USER {
            return Err(Errno::EINVAL);
        }
        let mut guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        guard.write(&self.tg_resources).dumpable = value;
        Ok(())
    }

    /// Snapshot `tg`'s resource state (used to seed a forked child).
    pub(crate) fn group_resources(&self, tg: Handle<ThreadGroup>) -> Option<GroupResources> {
        let guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        Some(*guard.read(&self.tg_resources))
    }

    /// Record that `tg` has completed an `execve(2)` (used by `setpgid(2)` to
    /// return `EACCES` when a parent tries to move a child after exec).
    pub fn mark_did_exec(&self, tg: Handle<ThreadGroup>) {
        if let Some(mut guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
            guard.write(&self.tg_resources).flags |= GROUP_FLAG_DID_EXEC;
        }
    }

    /// Whether `tg` has called `execve(2)` since it was forked.
    pub fn did_exec(&self, tg: Handle<ThreadGroup>) -> bool {
        self.tg_signal_lock
            .read(&self.thread_groups, tg)
            .is_some_and(|g| (g.read(&self.tg_resources).flags & GROUP_FLAG_DID_EXEC) != 0)
    }

    /// Read scheduling nice value (`-20..=19`, default `0`) of `tg`.
    pub fn nice(&self, tg: Handle<ThreadGroup>) -> Result<i32, Errno> {
        let guard = self
            .tg_signal_lock
            .read(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        let raw = ((guard.read(&self.tg_resources).flags >> 8) & 0xff) as u8 as i8;
        Ok(i32::from(raw))
    }

    /// Set scheduling nice value of `tg`, clamped to Linux's `-20..=19` range.
    ///
    /// Lowering the nice value (raising scheduling priority) below the current
    /// value requires `can_raise` (`CAP_SYS_NICE`); otherwise returns `Errno::EACCES`.
    pub fn set_nice(
        &self,
        tg: Handle<ThreadGroup>,
        prio: i32,
        can_raise: bool,
    ) -> Result<(), Errno> {
        let clamped_new = prio.clamp(-20, 19);
        let mut guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        let res = guard.write(&self.tg_resources);
        let cur_nice = i32::from(((res.flags >> 8) & 0xff) as u8 as i8);
        if clamped_new < cur_nice && !can_raise {
            return Err(Errno::EACCES);
        }
        res.flags = (res.flags & !0xff00) | (u32::from(clamped_new as i8 as u8) << 8);
        Ok(())
    }

    /// Whether `PR_SET_NO_NEW_PRIVS` is set on `task`.
    pub fn no_new_privs(&self, task: Handle<Task>) -> bool {
        self.task_identity
            .get_guarded(&self.tasks, task)
            .is_some_and(|id| (id.flags.load(Ordering::Acquire) & TASK_FLAG_NO_NEW_PRIVS) != 0)
    }

    /// Irreversibly enable `PR_SET_NO_NEW_PRIVS` on `task`.
    pub fn set_no_new_privs(&self, task: Handle<Task>) -> Result<(), Errno> {
        let id = self
            .task_identity
            .get_guarded(&self.tasks, task)
            .ok_or(Errno::ESRCH)?;
        id.flags.fetch_or(TASK_FLAG_NO_NEW_PRIVS, Ordering::AcqRel);
        Ok(())
    }

    /// Raw identity flags of `task` (used to inherit `no_new_privs` on `fork`/`clone`).
    pub(crate) fn task_identity_flags(&self, task: Handle<Task>) -> u32 {
        self.task_identity
            .get_guarded(&self.tasks, task)
            .map_or(0, |id| id.flags.load(Ordering::Acquire))
    }

    /// Seed `task`'s identity flags (used on `fork`/`clone`).
    pub(crate) fn set_task_identity_flags(&self, task: Handle<Task>, flags: u32) {
        if let Some(id) = self.task_identity.get_guarded(&self.tasks, task) {
            id.flags.store(flags, Ordering::Release);
        }
    }

    /// Task `comm` as a NUL-padded 16-byte buffer (`PR_GET_NAME`).
    pub fn comm(&self, task: Handle<Task>) -> [u8; TASK_COMM_LEN] {
        let mut out = [0u8; TASK_COMM_LEN];
        if let Some(id) = self.task_identity.get_guarded(&self.tasks, task) {
            out[..8].copy_from_slice(&id.comm_lo.load(Ordering::Acquire).to_le_bytes());
            out[8..].copy_from_slice(&id.comm_hi.load(Ordering::Acquire).to_le_bytes());
        }
        out
    }

    /// Set task `comm` (`PR_SET_NAME`), truncating to 15 bytes plus NUL.
    pub fn set_comm(&self, task: Handle<Task>, name: &[u8]) {
        let mut buf = [0u8; TASK_COMM_LEN];
        let len = name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name.len())
            .min(TASK_COMM_LEN - 1);
        buf[..len].copy_from_slice(&name[..len]);
        if let Some(id) = self.task_identity.get_guarded(&self.tasks, task) {
            id.comm_lo.store(
                u64::from_le_bytes(buf[..8].try_into().unwrap()),
                Ordering::Release,
            );
            id.comm_hi.store(
                u64::from_le_bytes(buf[8..].try_into().unwrap()),
                Ordering::Release,
            );
        }
    }

    /// Set `comm` to the basename of an executed path, as `execve` does.
    pub fn set_comm_from_exec_path(&self, task: Handle<Task>, path: &[u8]) {
        let base = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
        self.set_comm(task, base);
    }

    /// Parent-death signal of `task` (`PR_GET_PDEATHSIG`), `0` if none.
    pub fn pdeathsig(&self, task: Handle<Task>) -> i32 {
        self.task_identity
            .get_guarded(&self.tasks, task)
            .map_or(0, |id| id.pdeathsig.load(Ordering::Acquire) as i32)
    }

    /// Set the parent-death signal of `task` (`PR_SET_PDEATHSIG`; `0` clears).
    pub fn set_pdeathsig(&self, task: Handle<Task>, signo: i32) -> Result<(), Errno> {
        if signo != 0 && !crate::signal::is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let id = self
            .task_identity
            .get_guarded(&self.tasks, task)
            .ok_or(Errno::ESRCH)?;
        id.pdeathsig.store(signo as u32, Ordering::Release);
        Ok(())
    }

    /// Stored per-task CPU affinity bitmask (`sched_getaffinity`), or `0` when unset
    /// (meaning all online sandbox CPUs).
    pub fn cpu_affinity(&self, task: Handle<Task>) -> u64 {
        self.task_identity
            .get_guarded(&self.tasks, task)
            .map_or(0, |id| id.cpu_affinity.load(Ordering::Acquire))
    }

    /// Store per-task CPU affinity bitmask (`sched_setaffinity`).
    pub fn set_cpu_affinity(&self, task: Handle<Task>, mask: u64) -> Result<(), Errno> {
        let id = self
            .task_identity
            .get_guarded(&self.tasks, task)
            .ok_or(Errno::ESRCH)?;
        id.cpu_affinity.store(mask, Ordering::Release);
        Ok(())
    }
}

#[inline]
fn resource_index(resource: u32) -> Result<usize, Errno> {
    let idx = resource as usize;
    if idx < RLIM_NLIMITS {
        Ok(idx)
    } else {
        Err(Errno::EINVAL)
    }
}
