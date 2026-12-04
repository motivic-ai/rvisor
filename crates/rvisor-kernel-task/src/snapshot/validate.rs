use std::collections::{HashMap, HashSet};

use rvisor_kernel_abi::signal::{SIGKILL, SS_DISABLE, SigSet};

use crate::clock::ClockId;
use crate::futex::FUTEX_TID_MASK;
use crate::process::WAIT_EVENT_CONTINUED;
use crate::regs::{MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES};
use crate::resources::{NR_OPEN_HARD_MAX, RLIMIT_NOFILE};
use crate::restart::{
    RESTART_FLAG_ACTIVE, RESTART_FLAG_BYPASS_SECCOMP, RESTART_FLAG_DEADLINE_ARMED,
    RESTART_FLAG_SAVED_SIGMASK, RestartKind,
};
use crate::signal::{QueuedSigInfo, is_std_signal, is_uncatchable, is_valid_signal};

use super::{
    MAX_SNAPSHOT_ACTIONS_PER_TABLE, MAX_SNAPSHOT_CHILDREN_PER_GROUP, MAX_SNAPSHOT_GROUPS_PER_TASK,
    MAX_SNAPSHOT_MEMBERS_PER_GROUP, MAX_SNAPSHOT_PENDING_PER_QUEUE, MAX_SNAPSHOT_SIGNAL_HANDLERS,
    MAX_SNAPSHOT_TASKS, MAX_SNAPSHOT_THREAD_GROUPS, TaskTreeSnapshot, TaskTreeSnapshotError,
    ThreadGroupLifecycleSnapshot, check_bound,
};

/// Bitmask of all valid `RESTART_FLAG_*` bits in [`RestartRecord::flags`](crate::RestartRecord::flags).
const VALID_RESTART_FLAGS: u32 = RESTART_FLAG_ACTIVE
    | RESTART_FLAG_DEADLINE_ARMED
    | RESTART_FLAG_SAVED_SIGMASK
    | RESTART_FLAG_BYPASS_SECCOMP;

impl TaskTreeSnapshot {
    /// Validate all structural, security, and kernel invariants on this snapshot.
    pub fn validate(&self) -> Result<(), TaskTreeSnapshotError> {
        check_bound(
            "signal_handlers.len",
            self.signal_handlers.len() as u64,
            u64::from(MAX_SNAPSHOT_SIGNAL_HANDLERS),
        )?;
        check_bound(
            "thread_groups.len",
            self.thread_groups.len() as u64,
            u64::from(MAX_SNAPSHOT_THREAD_GROUPS),
        )?;
        check_bound(
            "tasks.len",
            self.tasks.len() as u64,
            u64::from(MAX_SNAPSHOT_TASKS),
        )?;

        if self.init_tgid == 0 || self.init_tgid > FUTEX_TID_MASK {
            return Err(TaskTreeSnapshotError::Validation("invalid init_tgid"));
        }
        if self.next_tid == 0 || self.next_tid > FUTEX_TID_MASK {
            return Err(TaskTreeSnapshotError::Validation("invalid next_tid"));
        }
        if self.thread_groups.is_empty() {
            return Err(TaskTreeSnapshotError::Validation(
                "snapshot has no thread groups",
            ));
        }

        // 1. Validate deduplicated SignalHandlers entries.
        let mut sighand_ids = HashSet::with_capacity(self.signal_handlers.len());
        for sh in &self.signal_handlers {
            if !sighand_ids.insert(sh.sighand_id) {
                return Err(TaskTreeSnapshotError::Validation("duplicate sighand_id"));
            }
            check_bound(
                "signal_handlers.actions.len",
                sh.actions.len() as u64,
                u64::from(MAX_SNAPSHOT_ACTIONS_PER_TABLE),
            )?;
            let mut seen_signos = 0u64;
            for &(signo, _) in &sh.actions {
                if !is_valid_signal(signo) || is_uncatchable(signo) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "invalid or uncatchable signal number in signal_handlers",
                    ));
                }
                let bit = SigSet::of(signo).0;
                if (seen_signos & bit) != 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate signal number in signal_handlers",
                    ));
                }
                seen_signos |= bit;
            }
        }

        // 2. Validate ThreadGroups and index by tgid.
        let mut tg_index: HashMap<u32, usize> = HashMap::with_capacity(self.thread_groups.len());
        let mut referenced_sighands: HashSet<u32> =
            HashSet::with_capacity(self.signal_handlers.len());
        let mut max_id = 0u32;
        let mut total_member_tids = 0usize;

        for (idx, tg) in self.thread_groups.iter().enumerate() {
            if tg.tgid == 0 || tg.tgid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid tgid"));
            }
            if tg.pgid == 0 || tg.pgid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid pgid"));
            }
            if tg.sid == 0 || tg.sid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid sid"));
            }
            if tg_index.insert(tg.tgid, idx).is_some() {
                return Err(TaskTreeSnapshotError::Validation("duplicate tgid"));
            }
            max_id = max_id.max(tg.tgid).max(tg.pgid).max(tg.sid);

            if !sighand_ids.contains(&tg.sighand_id) {
                return Err(TaskTreeSnapshotError::Validation("dangling sighand_id"));
            }
            referenced_sighands.insert(tg.sighand_id);
            if tg.exit_signal != 0 && !is_valid_signal(tg.exit_signal) {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid exit_signal in thread group",
                ));
            }
            if tg.wait_event_flags != 0
                && (tg.lifecycle != ThreadGroupLifecycleSnapshot::Alive
                    || tg.wait_event_flags != WAIT_EVENT_CONTINUED)
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid wait_event_flags",
                ));
            }
            if tg.dumpable > 2 {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid dumpable value in thread group",
                ));
            }
            let limits_ok = tg.limits.iter().all(|l| l.cur <= l.max)
                && tg.limits[RLIMIT_NOFILE as usize].max <= NR_OPEN_HARD_MAX;
            if !limits_ok {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid rlimits in thread group",
                ));
            }
            check_bound(
                "group_pending.len",
                tg.group_pending.len() as u64,
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            validate_pending_queue(
                &tg.group_pending,
                "out-of-range signal number in group_pending",
                "pending SIGKILL not allowed in group_pending",
                "duplicate standard signal in group_pending",
            )?;

            check_bound(
                "member_tids.len",
                tg.member_tids.len() as u64,
                u64::from(MAX_SNAPSHOT_MEMBERS_PER_GROUP),
            )?;
            check_bound(
                "child_tgids.len",
                tg.child_tgids.len() as u64,
                u64::from(MAX_SNAPSHOT_CHILDREN_PER_GROUP),
            )?;

            match tg.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => {
                    if tg.member_tids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "alive thread group has zero live tasks",
                        ));
                    }
                }
                ThreadGroupLifecycleSnapshot::Zombie { .. } => {
                    if !tg.member_tids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group has live member tasks",
                        ));
                    }
                    if !tg.child_tgids.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group cannot have children",
                        ));
                    }
                    if !tg.group_pending.is_empty() {
                        return Err(TaskTreeSnapshotError::Validation(
                            "zombie thread group cannot have group_pending signals",
                        ));
                    }
                }
            }

            let mut seen_members = HashSet::with_capacity(tg.member_tids.len());
            for &tid in &tg.member_tids {
                if !seen_members.insert(tid) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate tid in thread group member_tids",
                    ));
                }
            }
            total_member_tids = total_member_tids.saturating_add(tg.member_tids.len());

            let mut seen_children = HashSet::with_capacity(tg.child_tgids.len());
            for &child in &tg.child_tgids {
                if !seen_children.insert(child) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "duplicate child_tgid in thread group child_tgids",
                    ));
                }
            }
        }

        if referenced_sighands.len() != self.signal_handlers.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "unreferenced signal_handlers entry",
            ));
        }

        // 3. Validate init_tgid, parent links, child links, and acyclicity in O(N).
        let Some(&init_idx) = tg_index.get(&self.init_tgid) else {
            return Err(TaskTreeSnapshotError::Validation(
                "init_tgid missing from thread_groups",
            ));
        };
        let init_tg = &self.thread_groups[init_idx];
        if init_tg.parent_tgid != 0 {
            return Err(TaskTreeSnapshotError::Validation(
                "init thread group must have parent_tgid == 0",
            ));
        }
        if !matches!(init_tg.lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
            return Err(TaskTreeSnapshotError::Validation(
                "init thread group cannot be a zombie",
            ));
        }

        let mut expected_child_counts: HashMap<u32, usize> =
            HashMap::with_capacity(self.thread_groups.len());

        for tg in &self.thread_groups {
            if tg.tgid == self.init_tgid {
                if tg.parent_tgid != 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "init thread group must have parent_tgid == 0",
                    ));
                }
            } else {
                if tg.parent_tgid == 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "non-init thread group has parent_tgid == 0",
                    ));
                }
                let Some(&parent_idx) = tg_index.get(&tg.parent_tgid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "dangling parent_tgid reference",
                    ));
                };
                if !matches!(
                    self.thread_groups[parent_idx].lifecycle,
                    ThreadGroupLifecycleSnapshot::Alive
                ) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "zombie thread group cannot be a parent",
                    ));
                }
                *expected_child_counts.entry(tg.parent_tgid).or_insert(0) += 1;
            }

            // Verify every listed child_tgid points back to this parent.
            for &child_tgid in &tg.child_tgids {
                let Some(&child_idx) = tg_index.get(&child_tgid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "dangling child_tgid reference",
                    ));
                };
                if self.thread_groups[child_idx].parent_tgid != tg.tgid {
                    return Err(TaskTreeSnapshotError::Validation(
                        "child_tgids inconsistent with parent_tgid",
                    ));
                }
            }
        }

        // 3-state memoized ancestry check (0 = unvisited, 1 = visiting, 2 = verified)
        // proving acyclicity and reachability to init_tgid in strict O(N) time.
        let mut visit_state = vec![0u8; self.thread_groups.len()];
        visit_state[init_idx] = 2;
        let mut path = Vec::new();
        for start_idx in 0..self.thread_groups.len() {
            if visit_state[start_idx] == 2 {
                continue;
            }
            path.clear();
            let mut cur_idx = start_idx;
            loop {
                match visit_state[cur_idx] {
                    2 => break,
                    1 => {
                        return Err(TaskTreeSnapshotError::Validation(
                            "parent-child cycle detected in thread_groups",
                        ));
                    }
                    _ => {
                        visit_state[cur_idx] = 1;
                        path.push(cur_idx);
                        let parent_tgid = self.thread_groups[cur_idx].parent_tgid;
                        if parent_tgid == 0 {
                            return Err(TaskTreeSnapshotError::Validation(
                                "thread group ancestry does not reach init_tgid",
                            ));
                        }
                        let Some(&next_idx) = tg_index.get(&parent_tgid) else {
                            return Err(TaskTreeSnapshotError::Validation(
                                "dangling parent_tgid reference",
                            ));
                        };
                        cur_idx = next_idx;
                    }
                }
            }
            for &idx in &path {
                visit_state[idx] = 2;
            }
        }

        for tg in &self.thread_groups {
            let expected = expected_child_counts.get(&tg.tgid).copied().unwrap_or(0);
            if tg.child_tgids.len() != expected {
                return Err(TaskTreeSnapshotError::Validation(
                    "thread group child_tgids does not match parent_tgid links",
                ));
            }
        }

        // 4. Validate Tasks and member_tids bijection.
        let mut task_index: HashMap<u32, usize> = HashMap::with_capacity(self.tasks.len());
        for (idx, task) in self.tasks.iter().enumerate() {
            if task.tid == 0 || task.tid > FUTEX_TID_MASK {
                return Err(TaskTreeSnapshotError::Validation("invalid tid"));
            }
            if task_index.insert(task.tid, idx).is_some() {
                return Err(TaskTreeSnapshotError::Validation("duplicate tid"));
            }
            if task.tid != task.tgid && tg_index.contains_key(&task.tid) {
                return Err(TaskTreeSnapshotError::Validation(
                    "non-leader task tid collides with another thread group tgid",
                ));
            }
            max_id = max_id.max(task.tid);

            let Some(&owner_tg_idx) = tg_index.get(&task.tgid) else {
                return Err(TaskTreeSnapshotError::Validation(
                    "task references unknown tgid",
                ));
            };
            if !matches!(
                self.thread_groups[owner_tg_idx].lifecycle,
                ThreadGroupLifecycleSnapshot::Alive
            ) {
                return Err(TaskTreeSnapshotError::Validation(
                    "live task belongs to zombie thread group",
                ));
            }
            if task.pdeathsig != 0 && !is_valid_signal(task.pdeathsig) {
                return Err(TaskTreeSnapshotError::Validation(
                    "out-of-range pdeathsig in task",
                ));
            }
            check_bound(
                "task.groups.len",
                task.groups.len() as u64,
                u64::from(MAX_SNAPSHOT_GROUPS_PER_TASK),
            )?;
            let c = task.credentials;
            if [
                c.ruid, c.euid, c.suid, c.fsuid, c.rgid, c.egid, c.sgid, c.fsgid,
            ]
            .contains(&u32::MAX)
                || task.groups.contains(&u32::MAX)
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid u32::MAX uid/gid in task credentials or groups",
                ));
            }
            if let Some(ref ext) = task.fp_ext {
                if ext.feature_mask == 0 {
                    return Err(TaskTreeSnapshotError::Validation(
                        "task fp_ext feature_mask must be non-zero when present",
                    ));
                }
                if ext.tail.len() < MIN_FP_EXT_TAIL_BYTES {
                    return Err(TaskTreeSnapshotError::Validation(
                        "task fp_ext tail must contain at least the 64-byte XSAVE header",
                    ));
                }
                check_bound(
                    "task.fp_ext.tail.len",
                    ext.tail.len() as u64,
                    MAX_FP_EXT_TAIL_BYTES as u64,
                )?;
            }
            if task.private_state.sigaltstack_flags != 0
                && task.private_state.sigaltstack_flags != SS_DISABLE
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid sigaltstack_flags in task private_state",
                ));
            }
            if task.private_state.has_saved_sigmask > 1 {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid has_saved_sigmask in task private_state",
                ));
            }
            if RestartKind::from_u32(task.restart.restart_kind).is_none() {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid restart_kind in task RestartRecord",
                ));
            }
            if (task.restart.flags & !VALID_RESTART_FLAGS) != 0 {
                return Err(TaskTreeSnapshotError::Validation(
                    "unknown flags in task RestartRecord",
                ));
            }
            if (task.restart.flags & RESTART_FLAG_DEADLINE_ARMED) != 0
                && ClockId::from_u32(task.restart.clock_id).is_none()
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "invalid clock_id in task RestartRecord",
                ));
            }
            if !task.restart.pinned_wait_queue.is_invalid()
                || !task.restart.pinned_fd0.is_invalid()
                || !task.restart.pinned_fd1.is_invalid()
            {
                return Err(TaskTreeSnapshotError::Validation(
                    "non-invalid raw pinned handle in task RestartRecord",
                ));
            }
            if task.ptrace_resume_sig != 0 {
                if !is_valid_signal(task.ptrace_resume_sig) {
                    return Err(TaskTreeSnapshotError::Validation(
                        "out-of-range signal number in ptrace_resume_sig",
                    ));
                }
                if task.ptrace_resume_sig == SIGKILL {
                    return Err(TaskTreeSnapshotError::Validation(
                        "pending SIGKILL not allowed in ptrace_resume_sig",
                    ));
                }
            }
            check_bound(
                "task_pending.len",
                task.task_pending.len() as u64,
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            validate_pending_queue(
                &task.task_pending,
                "out-of-range signal number in task_pending",
                "pending SIGKILL not allowed in task_pending",
                "duplicate standard signal in task_pending",
            )?;
        }

        if total_member_tids != self.tasks.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "thread_groups member_tids count does not match tasks.len",
            ));
        }
        for tg in &self.thread_groups {
            let mut expected_as_id: Option<u32> = None;
            for &tid in &tg.member_tids {
                let Some(&idx) = task_index.get(&tid) else {
                    return Err(TaskTreeSnapshotError::Validation(
                        "member_tids references missing task",
                    ));
                };
                let task = &self.tasks[idx];
                if task.tgid != tg.tgid {
                    return Err(TaskTreeSnapshotError::Validation(
                        "member_tids task has mismatched tgid",
                    ));
                }
                match expected_as_id {
                    None => expected_as_id = Some(task.resources.address_space_id),
                    Some(as_id) if as_id != task.resources.address_space_id => {
                        return Err(TaskTreeSnapshotError::Validation(
                            "tasks in the same thread group must share address_space_id",
                        ));
                    }
                    Some(_) => {}
                }
            }
        }

        // 5. Verify next_tid strictly exceeds every existing tgid, tid, pgid, and sid.
        if self.next_tid <= max_id {
            return Err(TaskTreeSnapshotError::Validation(
                "next_tid must be strictly greater than all existing tgids, tids, pgids, and sids",
            ));
        }

        Ok(())
    }
}

fn validate_pending_queue(
    queue: &[QueuedSigInfo],
    err_invalid: &'static str,
    err_sigkill: &'static str,
    err_dup_std: &'static str,
) -> Result<(), TaskTreeSnapshotError> {
    let mut seen_std = 0u64;
    for info in queue {
        if !is_valid_signal(info.signo) {
            return Err(TaskTreeSnapshotError::Validation(err_invalid));
        }
        if info.signo == SIGKILL {
            return Err(TaskTreeSnapshotError::Validation(err_sigkill));
        }
        if is_std_signal(info.signo) {
            let bit = SigSet::of(info.signo).0;
            if (seen_std & bit) != 0 {
                return Err(TaskTreeSnapshotError::Validation(err_dup_std));
            }
            seen_std |= bit;
        }
    }
    Ok(())
}
