use rvisor_kernel_core::kind::{FileDescription, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle};

use crate::clock::SnapshotClocks;
use crate::creds::TaskCredentials;
use crate::regs::{
    FpExtState, MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES, TaskFpState, TaskGeneralRegs,
};
use crate::resources::{RLIM_NLIMITS, RLimit, TASK_COMM_LEN};
use crate::restart::RestartRecord;
use crate::signal::{PlainSigAction, QueuedSigInfo};
use crate::tables::TaskPrivateState;

use super::{
    MAX_SNAPSHOT_ACTIONS_PER_TABLE, MAX_SNAPSHOT_CHILDREN_PER_GROUP, MAX_SNAPSHOT_GROUPS_PER_TASK,
    MAX_SNAPSHOT_MEMBERS_PER_GROUP, MAX_SNAPSHOT_PENDING_PER_QUEUE, MAX_SNAPSHOT_SIGNAL_HANDLERS,
    MAX_SNAPSHOT_TASKS, MAX_SNAPSHOT_THREAD_GROUPS, SignalHandlersSnapshot,
    TASK_TREE_SNAPSHOT_MAGIC, TaskResourceIds, TaskSnapshot, TaskTreeSnapshot,
    TaskTreeSnapshotError, ThreadGroupLifecycleSnapshot, ThreadGroupSnapshot, check_bound,
};

// ----------------------------------------------------------------------------
// Deterministic `RVPT0005` Binary Codec
// ----------------------------------------------------------------------------

impl TaskTreeSnapshot {
    /// Encode this snapshot into the deterministic `RVPT0005` binary wire format.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            60 + self.signal_handlers.len() * 64
                + self.thread_groups.len() * 320
                + self.tasks.len() * 1100,
        );

        // Header (60 bytes)
        out.extend_from_slice(&TASK_TREE_SNAPSHOT_MAGIC);
        put_u32(&mut out, self.init_tgid);
        put_u32(&mut out, self.next_tid);
        put_u64(&mut out, self.sandbox_epoch);
        put_u64(&mut out, self.snapshot_clocks.monotonic_ns);
        put_u64(&mut out, self.snapshot_clocks.realtime_ns);
        put_u64(&mut out, self.snapshot_clocks.boottime_ns);
        put_u32(&mut out, self.signal_handlers.len() as u32);
        put_u32(&mut out, self.thread_groups.len() as u32);
        put_u32(&mut out, self.tasks.len() as u32);

        // SignalHandlers section
        for sh in &self.signal_handlers {
            put_u32(&mut out, sh.sighand_id);
            put_u32(&mut out, sh.actions.len() as u32);
            for &(signo, act) in &sh.actions {
                put_i32(&mut out, signo);
                put_u64(&mut out, act.handler);
                put_u64(&mut out, act.flags);
                put_u64(&mut out, act.restorer);
                put_u64(&mut out, act.mask);
            }
        }

        // ThreadGroups section
        for tg in &self.thread_groups {
            put_u32(&mut out, tg.tgid);
            put_u32(&mut out, tg.parent_tgid);
            put_u32(&mut out, tg.pgid);
            put_u32(&mut out, tg.sid);
            put_u32(&mut out, tg.sighand_id);
            let (tag, wait_status) = match tg.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => (0u8, 0i32),
                ThreadGroupLifecycleSnapshot::Zombie { wait_status } => (1u8, wait_status),
            };
            out.push(tag);
            out.push(u8::from(tg.is_child_subreaper));
            out.extend_from_slice(&[0u8; 2]);
            put_i32(&mut out, wait_status);
            put_u32(&mut out, tg.wait_event_flags);
            put_i32(&mut out, tg.exit_signal);
            put_u32(&mut out, tg.dumpable);
            for lim in &tg.limits {
                put_u64(&mut out, lim.cur);
                put_u64(&mut out, lim.max);
            }
            put_u32(&mut out, tg.group_pending.len() as u32);
            for info in &tg.group_pending {
                encode_siginfo(&mut out, info);
            }
            put_u32(&mut out, tg.member_tids.len() as u32);
            for &tid in &tg.member_tids {
                put_u32(&mut out, tid);
            }
            put_u32(&mut out, tg.child_tgids.len() as u32);
            for &child in &tg.child_tgids {
                put_u32(&mut out, child);
            }
        }

        // Tasks section
        for task in &self.tasks {
            put_u32(&mut out, task.tid);
            put_u32(&mut out, task.tgid);
            out.extend_from_slice(&task.comm);
            put_i32(&mut out, task.pdeathsig);
            put_u64(&mut out, task.cpu_affinity);
            put_u32(&mut out, task.resources.address_space_id);
            put_u32(&mut out, task.resources.fs_context_id);
            put_u32(&mut out, task.resources.fd_table_id);

            for &reg in &task.general_regs.x {
                put_u64(&mut out, reg);
            }
            put_u64(&mut out, task.general_regs.sp);
            put_u64(&mut out, task.general_regs.pc);
            put_u64(&mut out, task.general_regs.pstate);
            put_u64(&mut out, task.general_regs.tpidr_el0);
            put_u64(&mut out, task.general_regs.orig_x0);

            for pair in &task.fp_state.vregs {
                put_u64(&mut out, pair[0]);
                put_u64(&mut out, pair[1]);
            }
            put_u32(&mut out, task.fp_state.fpsr);
            put_u32(&mut out, task.fp_state.fpcr);
            put_u32(&mut out, task.fp_state.reserved[0]);
            put_u32(&mut out, task.fp_state.reserved[1]);

            match &task.fp_ext {
                None => out.push(0u8),
                Some(ext) => {
                    out.push(1u8);
                    put_u64(&mut out, ext.feature_mask);
                    put_u32(&mut out, ext.tail.len() as u32);
                    out.extend_from_slice(&ext.tail);
                }
            }

            put_u64(&mut out, task.private_state.clear_child_tid);
            put_u64(&mut out, task.private_state.set_child_tid);
            put_u64(&mut out, task.private_state.robust_list_head);
            put_u64(&mut out, task.private_state.robust_list_len);
            put_u64(&mut out, task.private_state.sigaltstack_sp);
            put_u64(&mut out, task.private_state.sigaltstack_size);
            put_u64(&mut out, task.private_state.blocked_mask);
            put_u64(&mut out, task.private_state.saved_sigmask);
            put_u32(&mut out, task.private_state.sigaltstack_flags);
            put_u32(&mut out, task.private_state.has_saved_sigmask);

            put_u64(&mut out, task.restart.pinned_fd0.to_u64());
            put_u64(&mut out, task.restart.pinned_fd1.to_u64());
            put_u64(&mut out, task.restart.pinned_wait_queue.to_u64());
            put_u64(&mut out, task.restart.pinned_aux);
            put_u64(&mut out, task.restart.bytes_transferred);
            put_u64(&mut out, task.restart.deadline_nanos);
            put_u64(&mut out, task.restart.syscall_nr);
            put_u64(&mut out, task.restart.saved_sigmask);
            for &arg in &task.restart.args {
                put_u64(&mut out, arg);
            }
            put_u32(&mut out, task.restart.clock_id);
            put_u32(&mut out, task.restart.flags);
            put_u32(&mut out, task.restart.restart_kind);
            put_u32(&mut out, task.restart.phase);

            put_i32(&mut out, task.ptrace_resume_sig);
            put_u32(&mut out, task.credentials.ruid);
            put_u32(&mut out, task.credentials.euid);
            put_u32(&mut out, task.credentials.suid);
            put_u32(&mut out, task.credentials.fsuid);
            put_u32(&mut out, task.credentials.rgid);
            put_u32(&mut out, task.credentials.egid);
            put_u32(&mut out, task.credentials.sgid);
            put_u32(&mut out, task.credentials.fsgid);
            put_u32(&mut out, task.groups.len() as u32);
            for &gid in &task.groups {
                put_u32(&mut out, gid);
            }
            put_u32(&mut out, task.task_pending.len() as u32);
            for info in &task.task_pending {
                encode_siginfo(&mut out, info);
            }
        }

        out
    }

    /// Decode and strictly validate an `RVPT0005` binary snapshot.
    ///
    /// Enforces hard upper bounds and remaining-byte checks BEFORE any
    /// `Vec::with_capacity` allocation and rejects trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, TaskTreeSnapshotError> {
        let mut r = Reader::new(bytes);

        let magic = r.take_array::<8>()?;
        if magic != TASK_TREE_SNAPSHOT_MAGIC {
            return Err(TaskTreeSnapshotError::InvalidMagic);
        }

        let init_tgid = r.take_u32()?;
        let next_tid = r.take_u32()?;
        let sandbox_epoch = r.take_u64()?;
        let snapshot_clocks = SnapshotClocks {
            monotonic_ns: r.take_u64()?,
            realtime_ns: r.take_u64()?,
            boottime_ns: r.take_u64()?,
        };
        let sh_count = r.take_u32()?;
        let tg_count = r.take_u32()?;
        let task_count = r.take_u32()?;

        // Check bounds AND verify input buffer backs the minimum encoded bytes
        // BEFORE calling `Vec::with_capacity`.
        const MIN_SH_BYTES: usize = 8;
        const MIN_TG_BYTES: usize = 20 + 4 + 16 + RLIM_NLIMITS * 16 + 12;
        const MIN_TASK_BYTES: usize = 48 + 288 + 528 + 1 + 72 + 128 + 4 + 32 + 4 + 4;
        const SIGACTION_BYTES: usize = 36;
        const SIGINFO_BYTES: usize = 124;

        check_bound(
            "signal_handlers_count",
            u64::from(sh_count),
            u64::from(MAX_SNAPSHOT_SIGNAL_HANDLERS),
        )?;
        check_bound(
            "thread_groups_count",
            u64::from(tg_count),
            u64::from(MAX_SNAPSHOT_THREAD_GROUPS),
        )?;
        check_bound(
            "tasks_count",
            u64::from(task_count),
            u64::from(MAX_SNAPSHOT_TASKS),
        )?;

        r.ensure_at_least(
            (sh_count as usize)
                .saturating_mul(MIN_SH_BYTES)
                .saturating_add((tg_count as usize).saturating_mul(MIN_TG_BYTES))
                .saturating_add((task_count as usize).saturating_mul(MIN_TASK_BYTES)),
        )?;

        let mut signal_handlers = Vec::with_capacity(sh_count as usize);
        for _ in 0..sh_count {
            let sighand_id = r.take_u32()?;
            let actions_count = r.take_u32()?;
            check_bound(
                "actions_count",
                u64::from(actions_count),
                u64::from(MAX_SNAPSHOT_ACTIONS_PER_TABLE),
            )?;
            r.ensure_at_least((actions_count as usize).saturating_mul(SIGACTION_BYTES))?;
            let mut actions = Vec::with_capacity(actions_count as usize);
            for _ in 0..actions_count {
                let signo = r.take_i32()?;
                let handler = r.take_u64()?;
                let flags = r.take_u64()?;
                let restorer = r.take_u64()?;
                let mask = r.take_u64()?;
                actions.push((
                    signo,
                    PlainSigAction {
                        handler,
                        flags,
                        restorer,
                        mask,
                    },
                ));
            }
            signal_handlers.push(SignalHandlersSnapshot {
                sighand_id,
                actions,
            });
        }

        let mut thread_groups = Vec::with_capacity(tg_count as usize);
        for _ in 0..tg_count {
            let tgid = r.take_u32()?;
            let parent_tgid = r.take_u32()?;
            let pgid = r.take_u32()?;
            let sid = r.take_u32()?;
            let sighand_id = r.take_u32()?;
            let lifecycle_tag = r.take_u8()?;
            let subreaper_byte = r.take_u8()?;
            let reserved = r.take_array::<2>()?;
            if reserved != [0, 0] {
                return Err(TaskTreeSnapshotError::InvalidEncoding(
                    "non-zero reserved bytes in ThreadGroupSnapshot",
                ));
            }
            let is_child_subreaper = match subreaper_byte {
                0 => false,
                1 => true,
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "invalid boolean byte for is_child_subreaper",
                    ));
                }
            };
            let wait_status = r.take_i32()?;
            let lifecycle = match lifecycle_tag {
                0 => {
                    if wait_status != 0 {
                        return Err(TaskTreeSnapshotError::InvalidEncoding(
                            "alive thread group has non-zero wait_status",
                        ));
                    }
                    ThreadGroupLifecycleSnapshot::Alive
                }
                1 => ThreadGroupLifecycleSnapshot::Zombie { wait_status },
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "unknown ThreadGroupLifecycleSnapshot tag",
                    ));
                }
            };
            let wait_event_flags = r.take_u32()?;
            let exit_signal = r.take_i32()?;
            let dumpable = r.take_u32()?;
            let mut limits = [RLimit::default(); RLIM_NLIMITS];
            for lim in &mut limits {
                lim.cur = r.take_u64()?;
                lim.max = r.take_u64()?;
            }

            let group_pending_count = r.take_u32()?;
            check_bound(
                "group_pending_count",
                u64::from(group_pending_count),
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            r.ensure_at_least((group_pending_count as usize).saturating_mul(SIGINFO_BYTES))?;
            let mut group_pending = Vec::with_capacity(group_pending_count as usize);
            for _ in 0..group_pending_count {
                group_pending.push(decode_siginfo(&mut r)?);
            }

            let member_count = r.take_u32()?;
            check_bound(
                "member_tids_count",
                u64::from(member_count),
                u64::from(MAX_SNAPSHOT_MEMBERS_PER_GROUP),
            )?;
            r.ensure_at_least((member_count as usize).saturating_mul(4))?;
            let mut member_tids = Vec::with_capacity(member_count as usize);
            for _ in 0..member_count {
                member_tids.push(r.take_u32()?);
            }

            let child_count = r.take_u32()?;
            check_bound(
                "child_tgids_count",
                u64::from(child_count),
                u64::from(MAX_SNAPSHOT_CHILDREN_PER_GROUP),
            )?;
            r.ensure_at_least((child_count as usize).saturating_mul(4))?;
            let mut child_tgids = Vec::with_capacity(child_count as usize);
            for _ in 0..child_count {
                child_tgids.push(r.take_u32()?);
            }

            thread_groups.push(ThreadGroupSnapshot {
                tgid,
                parent_tgid,
                pgid,
                sid,
                sighand_id,
                lifecycle,
                wait_event_flags,
                exit_signal,
                is_child_subreaper,
                dumpable,
                limits,
                group_pending,
                member_tids,
                child_tgids,
            });
        }

        let mut tasks = Vec::with_capacity(task_count as usize);
        for _ in 0..task_count {
            let tid = r.take_u32()?;
            let tgid = r.take_u32()?;
            let comm = r.take_array::<TASK_COMM_LEN>()?;
            let pdeathsig = r.take_i32()?;
            let cpu_affinity = r.take_u64()?;
            let resources = TaskResourceIds {
                address_space_id: r.take_u32()?,
                fs_context_id: r.take_u32()?,
                fd_table_id: r.take_u32()?,
            };

            let mut x = [0u64; 31];
            for slot in &mut x {
                *slot = r.take_u64()?;
            }
            let general_regs = TaskGeneralRegs {
                x,
                sp: r.take_u64()?,
                pc: r.take_u64()?,
                pstate: r.take_u64()?,
                tpidr_el0: r.take_u64()?,
                orig_x0: r.take_u64()?,
            };

            let mut vregs = [[0u64; 2]; 32];
            for pair in &mut vregs {
                pair[0] = r.take_u64()?;
                pair[1] = r.take_u64()?;
            }
            let fp_state = TaskFpState {
                vregs,
                fpsr: r.take_u32()?,
                fpcr: r.take_u32()?,
                reserved: [r.take_u32()?, r.take_u32()?],
            };

            let fp_ext = match r.take_u8()? {
                0 => None,
                1 => {
                    let feature_mask = r.take_u64()?;
                    let tail_len = r.take_u32()?;
                    if feature_mask == 0 {
                        return Err(TaskTreeSnapshotError::Validation(
                            "task fp_ext feature_mask must be non-zero when present",
                        ));
                    }
                    if (tail_len as usize) < MIN_FP_EXT_TAIL_BYTES {
                        return Err(TaskTreeSnapshotError::Validation(
                            "task fp_ext tail must contain at least the 64-byte XSAVE header",
                        ));
                    }
                    check_bound(
                        "task.fp_ext.tail.len",
                        u64::from(tail_len),
                        MAX_FP_EXT_TAIL_BYTES as u64,
                    )?;
                    let tail = r.take_bytes(tail_len as usize)?.to_vec();
                    Some(FpExtState { feature_mask, tail })
                }
                _ => {
                    return Err(TaskTreeSnapshotError::InvalidEncoding(
                        "invalid boolean byte for task.fp_ext",
                    ));
                }
            };

            let private_state = TaskPrivateState {
                clear_child_tid: r.take_u64()?,
                set_child_tid: r.take_u64()?,
                robust_list_head: r.take_u64()?,
                robust_list_len: r.take_u64()?,
                sigaltstack_sp: r.take_u64()?,
                sigaltstack_size: r.take_u64()?,
                blocked_mask: r.take_u64()?,
                saved_sigmask: r.take_u64()?,
                deferred: DeferredList::new(),
                sigaltstack_flags: r.take_u32()?,
                has_saved_sigmask: r.take_u32()?,
            };

            let pinned_fd0 = Handle::<FileDescription>::from_u64(r.take_u64()?);
            let pinned_fd1 = Handle::<FileDescription>::from_u64(r.take_u64()?);
            let pinned_wait_queue = Handle::<WaitQueue>::from_u64(r.take_u64()?);
            let pinned_aux = r.take_u64()?;
            let bytes_transferred = r.take_u64()?;
            let deadline_nanos = r.take_u64()?;
            let syscall_nr = r.take_u64()?;
            let saved_sigmask = r.take_u64()?;
            let mut args = [0u64; 6];
            for arg in &mut args {
                *arg = r.take_u64()?;
            }
            let restart = RestartRecord {
                pinned_fd0,
                pinned_fd1,
                pinned_wait_queue,
                pinned_aux,
                bytes_transferred,
                deadline_nanos,
                syscall_nr,
                saved_sigmask,
                args,
                clock_id: r.take_u32()?,
                flags: r.take_u32()?,
                restart_kind: r.take_u32()?,
                phase: r.take_u32()?,
            };

            let ptrace_resume_sig = r.take_i32()?;
            let credentials = TaskCredentials {
                ruid: r.take_u32()?,
                euid: r.take_u32()?,
                suid: r.take_u32()?,
                fsuid: r.take_u32()?,
                rgid: r.take_u32()?,
                egid: r.take_u32()?,
                sgid: r.take_u32()?,
                fsgid: r.take_u32()?,
            };
            let groups_count = r.take_u32()?;
            check_bound(
                "task.groups.len",
                u64::from(groups_count),
                u64::from(MAX_SNAPSHOT_GROUPS_PER_TASK),
            )?;
            r.ensure_at_least((groups_count as usize).saturating_mul(4))?;
            let mut groups = Vec::with_capacity(groups_count as usize);
            for _ in 0..groups_count {
                groups.push(r.take_u32()?);
            }
            let task_pending_count = r.take_u32()?;
            check_bound(
                "task_pending_count",
                u64::from(task_pending_count),
                u64::from(MAX_SNAPSHOT_PENDING_PER_QUEUE),
            )?;
            r.ensure_at_least((task_pending_count as usize).saturating_mul(SIGINFO_BYTES))?;
            let mut task_pending = Vec::with_capacity(task_pending_count as usize);
            for _ in 0..task_pending_count {
                task_pending.push(decode_siginfo(&mut r)?);
            }

            tasks.push(TaskSnapshot {
                tid,
                tgid,
                comm,
                pdeathsig,
                cpu_affinity,
                resources,
                general_regs,
                fp_state,
                fp_ext,
                private_state,
                restart,
                ptrace_resume_sig,
                credentials,
                groups,
                task_pending,
            });
        }

        if r.remaining() != 0 {
            return Err(TaskTreeSnapshotError::TrailingBytes(r.remaining()));
        }

        let snapshot = Self {
            init_tgid,
            next_tid,
            sandbox_epoch,
            snapshot_clocks,
            signal_handlers,
            thread_groups,
            tasks,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }
}

#[inline]
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn encode_siginfo(out: &mut Vec<u8>, info: &QueuedSigInfo) {
    put_i32(out, info.signo);
    put_i32(out, info.errno);
    put_i32(out, info.code);
    out.extend_from_slice(&info.fields);
}

fn decode_siginfo(r: &mut Reader<'_>) -> Result<QueuedSigInfo, TaskTreeSnapshotError> {
    Ok(QueuedSigInfo {
        signo: r.take_i32()?,
        errno: r.take_i32()?,
        code: r.take_i32()?,
        _pad: 0,
        fields: r.take_array::<112>()?,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[inline]
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[inline]
    fn ensure_at_least(&self, n: usize) -> Result<(), TaskTreeSnapshotError> {
        if self.remaining() < n {
            Err(TaskTreeSnapshotError::Truncated)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn take_u8(&mut self) -> Result<u8, TaskTreeSnapshotError> {
        self.ensure_at_least(1)?;
        let b = self.bytes[self.pos];
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], TaskTreeSnapshotError> {
        self.ensure_at_least(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(&self.bytes[self.pos..self.pos + N]);
        self.pos += N;
        Ok(arr)
    }

    #[inline]
    fn take_bytes(&mut self, n: usize) -> Result<&'a [u8], TaskTreeSnapshotError> {
        self.ensure_at_least(n)?;
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    #[inline]
    fn take_u32(&mut self) -> Result<u32, TaskTreeSnapshotError> {
        Ok(u32::from_le_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn take_i32(&mut self) -> Result<i32, TaskTreeSnapshotError> {
        Ok(i32::from_le_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn take_u64(&mut self) -> Result<u64, TaskTreeSnapshotError> {
        Ok(u64::from_le_bytes(self.take_array::<8>()?))
    }
}
