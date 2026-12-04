#![forbid(unsafe_code)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTART, SA_RESTORER, SA_SIGINFO, SIG_BLOCK, SIGCHLD, SIGCONT,
    SIGKILL, SIGSTOP, SIGUSR1, SIGUSR2, SS_DISABLE, SS_ONSTACK, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_core::kind::{AddressSpace, FdTable, FileDescription, FsContext, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, TableConfig, held_lock_count};
use rvisor_kernel_task::{
    CLD_CONTINUED, CLD_STOPPED, ClockId, Deadline, ExitStatus, FUTEX_TID_MASK, ForkOptions,
    MINSIGSTKSZ_ARM64, PlainSigAction, QueuedSigInfo, RESTART_FLAG_ACTIVE,
    RESTART_FLAG_BYPASS_SECCOMP, RESTART_FLAG_DEADLINE_ARMED, RLIMIT_NOFILE, RLimit,
    ROBUST_LIST_HEAD_SIZE, RestartKind, RestartRecord, SignalHandlersSnapshot,
    TASK_TREE_SNAPSHOT_MAGIC, TaskCredentials, TaskFpState, TaskGeneralRegs, TaskHandleSet,
    TaskResourceIds, TaskTables, TaskTreeSnapshot, TaskTreeSnapshotError, ThreadCloneOptions,
    ThreadGroupLifecycleSnapshot, WAIT_EVENT_CONTINUED, WAIT_EVENT_STOPPED, WCONTINUED, WNOHANG,
    wexitstatus, wifexited,
};

fn make_siginfo(signo: i32, code: i32, byte: u8) -> SigInfo {
    SigInfo {
        signo,
        errno: 0,
        code,
        _pad: 0,
        fields: [byte; 112],
    }
}

#[test]
fn test1_multiprocess_fork_tree_zombies_pgid_sid_subreaper() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Bump sandbox_epoch so we verify non-default epoch preservation.
    let epoch = tables.bump_sandbox_epoch();
    assert!(epoch >= 2);

    // Init (tgid 1)
    let init_handles = TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(10, 1),
        fd_table: Handle::<FdTable>::from_raw_parts(20, 1),
        fs_context: Handle::<FsContext>::from_raw_parts(30, 1),
        ..TaskHandleSet::default()
    };
    let init = tables.spawn_init_process(&thread, init_handles).unwrap();
    assert_eq!(init.tgid, 1);
    tables.set_comm(init.task, b"init");

    // Child A (tgid 2): new session (setsid -> pgid=2, sid=2), child subreaper, custom rlimit.
    let child_a_handles = TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(11, 1),
        fd_table: Handle::<FdTable>::from_raw_parts(21, 1),
        fs_context: Handle::<FsContext>::from_raw_parts(31, 1),
        ..TaskHandleSet::default()
    };
    let child_a = tables
        .fork_process(
            &init.owner,
            ForkOptions {
                handles: child_a_handles,
                ..ForkOptions::default()
            },
            &thread,
        )
        .unwrap();
    assert_eq!(child_a.tgid, 2);
    tables.set_comm(child_a.task, b"child-a");
    assert_eq!(tables.set_sid(child_a.thread_group), Ok(2));
    tables
        .set_child_subreaper(child_a.thread_group, true)
        .unwrap();
    let custom_nofile = RLimit { cur: 128, max: 512 };
    tables
        .set_rlimit(child_a.thread_group, RLIMIT_NOFILE, custom_nofile)
        .unwrap();
    tables.set_dumpable(child_a.thread_group, 0).unwrap();

    // Grandchild B (tgid 3): alive, own process group (pgid=3, sid=2).
    let gc_b = tables
        .fork_process(&child_a.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(gc_b.tgid, 3);
    tables.set_comm(gc_b.task, b"grandchild-b");
    assert_eq!(tables.set_pgid(gc_b.thread_group, 0), Ok(3));

    // Grandchild C (tgid 4): exits with code 42 -> unreaped Zombie!
    let gc_c = tables
        .fork_process(&child_a.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(gc_c.tgid, 4);
    let exit_res = tables.exit_task_with_status(gc_c.owner, ExitStatus::Normal(42), &thread);
    assert!(exit_res.was_last_in_group);
    assert_eq!(tables.thread_group_is_zombie(gc_c.thread_group), Some(true));

    // Capture full process tree.
    let live_owners = [
        (init.task, &init.owner),
        (child_a.task, &child_a.owner),
        (gc_b.task, &gc_b.owner),
    ];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    assert_eq!(held_lock_count(), 0);
    assert_eq!(snap.init_tgid, 1);
    assert_eq!(snap.next_tid, 5);
    assert_eq!(snap.sandbox_epoch, epoch);
    assert_eq!(snap.thread_groups.len(), 4);
    assert_eq!(snap.tasks.len(), 3);

    // Round-trip through RVPT0003 binary codec.
    let bytes = snap.encode();
    assert_eq!(&bytes[..8], &TASK_TREE_SNAPSHOT_MAGIC);
    let decoded = TaskTreeSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded, snap);

    // Restore into a brand-new TaskTables.
    let mut restored_resource_map: HashMap<u32, TaskResourceIds> = HashMap::new();
    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |tid, ids| {
            restored_resource_map.insert(tid, ids);
            TaskHandleSet {
                address_space: if ids.address_space_id != 0 {
                    Handle::<AddressSpace>::from_raw_parts(ids.address_space_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                fd_table: if ids.fd_table_id != 0 {
                    Handle::<FdTable>::from_raw_parts(ids.fd_table_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                fs_context: if ids.fs_context_id != 0 {
                    Handle::<FsContext>::from_raw_parts(ids.fs_context_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                ..TaskHandleSet::default()
            }
        },
    )
    .unwrap();
    assert_eq!(held_lock_count(), 0);

    let rt = &restored.tables;
    assert_eq!(rt.sandbox_epoch(), epoch);
    assert_eq!(restored.thread_groups.len(), 4);
    assert_eq!(restored.tasks.len(), 3);
    // 1-based slot IDs: slot N -> N + 1, Handle::INVALID -> 0.
    assert_eq!(
        restored_resource_map[&1],
        TaskResourceIds {
            address_space_id: 11,
            fs_context_id: 31,
            fd_table_id: 21,
        }
    );
    assert_eq!(
        restored_resource_map[&2],
        TaskResourceIds {
            address_space_id: 12,
            fs_context_id: 32,
            fd_table_id: 22,
        }
    );

    // Verify exact TGIDs, parent links, PGIDs, SIDs, subreaper, limits, dumpable, and zombie state.
    let tg1 = restored.thread_groups[&1];
    let tg2 = restored.thread_groups[&2];
    let tg3 = restored.thread_groups[&3];
    let tg4 = restored.thread_groups[&4];

    assert_eq!(rt.init_thread_group(), tg1);
    assert_eq!(rt.find_thread_group_by_pid(1), Some(tg1));
    assert_eq!(rt.find_thread_group_by_pid(2), Some(tg2));
    assert_eq!(rt.find_thread_group_by_pid(3), Some(tg3));
    assert_eq!(rt.find_thread_group_by_pid(4), Some(tg4));
    assert_eq!(rt.find_task_by_tid(1), Some(restored.tasks[&1].0));
    assert_eq!(rt.find_task_by_tid(2), Some(restored.tasks[&2].0));
    assert_eq!(rt.find_task_by_tid(3), Some(restored.tasks[&3].0));
    assert_eq!(rt.find_task_by_tid(4), None);

    assert_eq!(rt.thread_group_ppid(tg1, &thread), Some(0));
    assert_eq!(rt.thread_group_ppid(tg2, &thread), Some(1));
    assert_eq!(rt.thread_group_ppid(tg3, &thread), Some(2));
    assert_eq!(rt.thread_group_ppid(tg4, &thread), Some(2));

    assert_eq!(rt.thread_group_pgid_sid(tg1), Some((1, 1)));
    assert_eq!(rt.thread_group_pgid_sid(tg2), Some((2, 2)));
    assert_eq!(rt.thread_group_pgid_sid(tg3), Some((3, 2)));
    assert_eq!(rt.thread_group_pgid_sid(tg4), Some((2, 2)));

    assert_eq!(rt.is_child_subreaper(tg1), Some(false));
    assert_eq!(rt.is_child_subreaper(tg2), Some(true));
    assert_eq!(rt.rlimit(tg2, RLIMIT_NOFILE), Ok(custom_nofile));
    assert_eq!(rt.dumpable(tg2), Ok(0));
    assert_eq!(rt.thread_group_is_zombie(tg4), Some(true));

    // Reap restored zombie grandchild C via wait_for_child on restored child A!
    let mut deferred = DeferredList::new();
    let reaped = rt
        .wait_for_child(
            &restored.tasks[&2].1,
            -1,
            WNOHANG,
            &mut thread,
            &mut deferred,
        )
        .unwrap()
        .expect("zombie grandchild C must be reapable");
    assert_eq!(reaped.pid, 4);
    assert!(wifexited(reaped.wstatus));
    assert_eq!(wexitstatus(reaped.wstatus), 42);
    assert_eq!(rt.find_thread_group_by_pid(4), None);
    let _ = rt.drain_deferred_list(&mut deferred, &thread, |_| {});

    // Spawning a new child after restore must get tid >= next_tid (5) with zero collision.
    let new_child = rt
        .fork_process(&restored.tasks[&1].1, ForkOptions::default(), &thread)
        .unwrap();
    assert!(new_child.tid >= 5);
    assert_eq!(new_child.tid, 5);
    assert_eq!(new_child.tgid, 5);
}

#[test]
fn snapshot_continued_wait() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mut init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let sigchld = SigSet::of(SIGCHLD);
    tables.set_blocked_mask(&mut init.owner, sigchld);
    tables.notify_group_stopped(child.thread_group, SIGSTOP, &thread);
    assert_eq!(
        tables
            .dequeue_signal_in_set(&init.owner, &thread, sigchld)
            .unwrap()
            .code,
        CLD_STOPPED
    );
    tables
        .queue_group_signal(child.thread_group, SIGCONT, SigInfo::default(), &thread)
        .unwrap();

    let mut deferred = DeferredList::new();
    let pid = child.tgid as i32;
    let options = WCONTINUED | WNOHANG;
    for collected in [false, true] {
        if collected {
            let event = tables
                .wait_for_child(&init.owner, pid, options, &mut thread, &mut deferred)
                .unwrap()
                .unwrap();
            assert_eq!((event.pid, event.wstatus), (child.tgid, 0xffff));
        }
        let snap = tables
            .capture_task_tree_snapshot(
                &thread,
                &[(init.task, &init.owner), (child.task, &child.owner)],
                |_, h| TaskResourceIds::from_handle_set(h),
            )
            .unwrap();
        let restored = TaskTables::restore_task_tree_snapshot(
            Arc::clone(&domain),
            TableConfig::small(),
            &thread,
            &snap,
            |_, _| TaskHandleSet::default(),
        )
        .unwrap();
        let parent = &restored.tasks[&init.tid].1;
        let mut wait = |flags| {
            restored
                .tables
                .wait_for_child(parent, pid, flags, &mut thread, &mut deferred)
                .unwrap()
        };
        assert_eq!(wait(WNOHANG), None);
        assert_eq!(
            wait(options).map(|r| (r.pid, r.wstatus)),
            (!collected).then_some((child.tgid, 0xffff))
        );
        assert_eq!(wait(options), None);
        assert_eq!(
            restored
                .tables
                .dequeue_signal_in_set(parent, &thread, sigchld)
                .unwrap()
                .code,
            CLD_CONTINUED
        );
        assert!(
            restored
                .tables
                .dequeue_signal_in_set(parent, &thread, sigchld)
                .is_none()
        );
    }
}

#[test]
fn snapshot_continued_codec() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    tables.notify_group_stopped(child.thread_group, SIGSTOP, &thread);
    let _parent = tables.park_owner(init.owner);
    let _child = tables.park_owner(child.owner);
    let capture = || {
        tables
            .capture_task_tree_snapshot_stopped(&thread, |_, h| TaskResourceIds::from_handle_set(h))
    };
    assert!(matches!(
        capture(),
        Err(TaskTreeSnapshotError::UnsupportedState {
            reason: "thread group is stopped by a job-control signal",
            ..
        })
    ));
    tables.notify_group_continued(child.thread_group, &thread);
    let mut snap = capture().unwrap();
    assert_eq!(snap.thread_groups[1].tgid, child.tgid);
    assert_eq!(snap.thread_groups[1].wait_event_flags, WAIT_EVENT_CONTINUED);
    assert_eq!(TaskTreeSnapshot::decode(&snap.encode()).unwrap(), snap);
    for invalid in [
        WAIT_EVENT_STOPPED,
        WAIT_EVENT_STOPPED | WAIT_EVENT_CONTINUED,
        1 << 31,
    ] {
        snap.thread_groups[1].wait_event_flags = invalid;
        assert_eq!(
            TaskTreeSnapshot::decode(&snap.encode()),
            Err(TaskTreeSnapshotError::Validation(
                "invalid wait_event_flags"
            ))
        );
    }
}

#[test]
fn test2_multithreaded_regs_restart_signals_sigaltstack_cleartid() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let mut init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let tg = init.thread_group;
    tables.set_comm(init.task, b"main-thread");

    // Catch SIGUSR1 so it's deliverable and not ignored.
    let usr1_act = KernelSigAction {
        handler: 0x0040_1234,
        flags: SA_RESTORER | SA_ONSTACK | SA_SIGINFO | SA_RESTART,
        restorer: 0x0040_5678,
        mask: SigSet::of(SIGUSR2),
    };
    tables
        .sigaction(tg, SIGUSR1, Some(usr1_act), &thread)
        .unwrap();

    // Configure init thread state.
    let mut init_regs = TaskGeneralRegs::default();
    init_regs.x[0] = 0x1111;
    init_regs.x[30] = 0xDEAD_BEEF;
    init_regs.sp = 0x7FFF_F000;
    init_regs.pc = 0x0040_0000;
    init_regs.tpidr_el0 = 0x0050_0000;
    init_regs.orig_x0 = 0xAAAA;
    *tables.general_regs_mut(&mut init.owner) = init_regs;

    let mut init_fp = TaskFpState::default();
    init_fp.vregs[0] = [0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210];
    init_fp.fpsr = 0x12;
    init_fp.fpcr = 0x34;
    *tables.fp_state_mut(&mut init.owner) = init_fp;

    tables.set_clear_child_tid(&mut init.owner, 0x6000_0004);
    tables
        .set_robust_list(&mut init.owner, 0x6000_1000, ROBUST_LIST_HEAD_SIZE)
        .unwrap();
    tables.set_pdeathsig(init.task, SIGUSR2).unwrap();
    tables
        .sigaltstack(
            &mut init.owner,
            Some(SignalStack {
                sp: 0x7000_0000,
                flags: 0,
                _pad: 0,
                size: MINSIGSTKSZ_ARM64 * 2,
            }),
            0x7FFF_F000,
        )
        .unwrap();
    // Block SIGUSR2 on init (SIGUSR1 remains unblocked).
    tables
        .sigprocmask(&mut init.owner, SIG_BLOCK, Some(SigSet::of(SIGUSR2)))
        .unwrap();

    // Spawn 3 worker threads in the same ThreadGroup with distinct state.
    let mut workers = Vec::new();
    for i in 1u64..=3 {
        let mut regs = TaskGeneralRegs::default();
        regs.x[1] = i * 100;
        regs.pc = 0x0040_1000 + i * 0x100;
        regs.sp = 0x7FFE_0000 - i * 0x4000;
        regs.tpidr_el0 = 0x0050_0000 + i * 0x1000;

        let mut fp = TaskFpState::default();
        fp.vregs[i as usize] = [i * 11, i * 22];
        fp.fpsr = i as u32;

        let blocked = if i == 1 {
            // Worker 1 blocks both SIGUSR1 and RT 40.
            SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(40).0)
        } else if i == 2 {
            // Worker 2 blocks SIGUSR2 only.
            SigSet::of(SIGUSR2)
        } else {
            // Worker 3 blocks nothing.
            SigSet::EMPTY
        };

        let mut w = tables
            .clone_thread_with_options(
                &init.owner,
                ThreadCloneOptions {
                    blocked_mask: Some(blocked),
                    tls: regs.tpidr_el0,
                    stack_sp: Some(regs.sp),
                    sigaltstack: Some(SignalStack {
                        sp: 0x7100_0000 + i * 0x10000,
                        flags: 0,
                        _pad: 0,
                        size: MINSIGSTKSZ_ARM64 * 4,
                    }),
                    clear_child_tid: 0x6100_0000 + i * 8,
                    set_child_tid: 0x6200_0000 + i * 8,
                    general_regs: Some(regs),
                    fp_state: Some(fp),
                    handles: None,
                },
                &thread,
            )
            .unwrap();
        tables.set_comm(w.task, format!("worker-{i}").as_bytes());
        tables.set_pdeathsig(w.task, SIGUSR1).unwrap();
        tables.set_cpu_affinity(w.task, 1u64 << (i % 4)).unwrap();

        // Arm a RestartRecord (e.g. FutexWait with absolute monotonic deadline) on worker 1.
        if i == 1 {
            let rr = tables.restart_record_mut(&mut w.owner);
            rr.arm(98 /* SYS_futex */, RestartKind::RestartBlock, 2);
            rr.set_deadline(Deadline::new(ClockId::Monotonic, 999_000_000_000));
            rr.set_saved_sigmask(SigSet::of(SIGUSR1));
            rr.set_bypass_seccomp(true);
            rr.args = [0x6000_0000, 128, 7, 0, 0, 0];
            rr.bytes_transferred = 42;
            rr.pinned_aux = 0xCAFE_BABE;
            assert_ne!(rr.flags & RESTART_FLAG_BYPASS_SECCOMP, 0);
        }

        workers.push(w);
    }

    // Queue thread-directed signals:
    // - Worker 1 has SIGUSR1 (blocked) and RT 40 x2 (blocked) -> NOT deliverable on worker 1.
    // - Worker 2 has SIGUSR1 (unblocked) -> deliverable on worker 2!
    tables
        .queue_task_signal(
            workers[0].task,
            SIGUSR1,
            make_siginfo(SIGUSR1, -1, 0x11),
            &thread,
        )
        .unwrap();
    tables
        .queue_task_signal(workers[0].task, 40, make_siginfo(40, -1, 0x22), &thread)
        .unwrap();
    tables
        .queue_task_signal(workers[0].task, 40, make_siginfo(40, -1, 0x33), &thread)
        .unwrap();
    tables
        .queue_task_signal(
            workers[1].task,
            SIGUSR1,
            make_siginfo(SIGUSR1, -2, 0x44),
            &thread,
        )
        .unwrap();

    // Queue group-directed signal: SIGUSR2 (blocked on init & worker 2, unblocked on worker 1 & 3!).
    tables
        .queue_group_signal(tg, SIGUSR2, make_siginfo(SIGUSR2, -3, 0x55), &thread)
        .unwrap();

    // Record pre-snapshot deliverable state for every thread.
    let pre_deliverable = [
        (
            init.tid,
            tables.has_deliverable_signal(&init.owner, &thread),
        ),
        (
            workers[0].tid,
            tables.has_deliverable_signal(&workers[0].owner, &thread),
        ),
        (
            workers[1].tid,
            tables.has_deliverable_signal(&workers[1].owner, &thread),
        ),
        (
            workers[2].tid,
            tables.has_deliverable_signal(&workers[2].owner, &thread),
        ),
    ];
    // init blocks SIGUSR2 -> false; worker 1 does NOT block SIGUSR2 -> true;
    // worker 2 has unblocked SIGUSR1 -> true; worker 3 does NOT block SIGUSR2 -> true.
    assert_eq!(
        pre_deliverable,
        [(1, false), (2, true), (3, true), (4, true)]
    );

    // Capture -> encode -> decode -> restore.
    let live_owners = [
        (init.task, &init.owner),
        (workers[0].task, &workers[0].owner),
        (workers[1].task, &workers[1].owner),
        (workers[2].task, &workers[2].owner),
    ];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    let encoded = snap.encode();
    let decoded = TaskTreeSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    let rt = &restored.tables;

    // Verify every thread's registers, FP state, private state, restart record, comm, pdeathsig,
    // and deliverable signal status.
    for (orig_tid, expected_deliv) in pre_deliverable {
        let (r_task, r_owner) = &restored.tasks[&orig_tid];
        assert_eq!(
            rt.has_deliverable_signal(r_owner, &thread),
            expected_deliv,
            "has_deliverable_signal mismatch for tid={orig_tid}"
        );
        let orig_owner = if orig_tid == init.tid {
            &init.owner
        } else {
            &workers[(orig_tid - 2) as usize].owner
        };
        assert_eq!(rt.general_regs(r_owner), tables.general_regs(orig_owner));
        assert_eq!(rt.fp_state(r_owner), tables.fp_state(orig_owner));
        assert_eq!(
            rt.restart_record(r_owner),
            tables.restart_record(orig_owner)
        );
        assert_eq!(rt.private_state(r_owner), tables.private_state(orig_owner));
        assert_eq!(rt.comm(*r_task), tables.comm(orig_owner.handle()));
        assert_eq!(rt.pdeathsig(*r_task), tables.pdeathsig(orig_owner.handle()));
        assert_eq!(
            rt.cpu_affinity(*r_task),
            tables.cpu_affinity(orig_owner.handle())
        );
        assert_eq!(
            rt.pending_signals(r_owner, &thread),
            tables.pending_signals(orig_owner, &thread)
        );
    }

    // Verify RestartRecord details on restored worker 1 (tid 2).
    let rr = rt.restart_record(&restored.tasks[&2].1);
    assert!(rr.is_active());
    assert_eq!(rr.kind(), RestartKind::RestartBlock);
    assert_eq!(rr.syscall_nr, 98);
    assert_eq!(
        rr.deadline(),
        Some(Deadline::new(ClockId::Monotonic, 999_000_000_000))
    );
    assert_eq!(rr.saved_sigmask(), Some(SigSet::of(SIGUSR1)));
    assert!(rr.bypass_seccomp());
    assert_eq!(rr.bytes_transferred, 42);
    assert_eq!(rr.pinned_aux, 0xCAFE_BABE);

    // Unblock worker 1 (tid 2) and verify FIFO RT signal payload order!
    let mut restored_tasks = restored.tasks;
    let (_, w1_owner) = restored_tasks.get_mut(&2).unwrap();
    rt.set_blocked_mask(w1_owner, SigSet::EMPTY);
    let mut delivered = Vec::new();
    while let Some(sig) = rt.dequeue_deliverable_signal(w1_owner, &thread) {
        delivered.push((sig.signo, sig.info.fields[0], sig.from_group_queue));
    }
    assert_eq!(
        delivered,
        vec![
            (SIGUSR1, 0x11, false),
            (40, 0x22, false),
            (40, 0x33, false),
            (SIGUSR2, 0x55, true),
        ]
    );
}

#[test]
fn test2b_alive_group_with_exited_leader_roundtrips() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let worker = tables
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    assert_eq!(child.tgid, 2);
    assert_eq!(worker.tid, 3);
    assert_eq!(worker.tgid, 2);

    // Leader thread (tid 2) exits while worker thread (tid 3) keeps tgid 2 alive!
    let res = tables.exit_task_with_status(child.owner, ExitStatus::Normal(0), &thread);
    assert!(!res.was_last_in_group);
    assert_eq!(
        tables.thread_group_is_zombie(child.thread_group),
        Some(false)
    );

    let live_owners = [(init.task, &init.owner), (worker.task, &worker.owner)];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    let decoded = TaskTreeSnapshot::decode(&snap.encode()).unwrap();

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    assert_eq!(restored.tasks.len(), 2);
    assert!(restored.tasks.contains_key(&1));
    assert!(!restored.tasks.contains_key(&2));
    assert!(restored.tasks.contains_key(&3));
    assert_eq!(
        restored.tables.find_task_by_tid(2),
        None,
        "exited leader tid must not exist in pid_index"
    );
    assert_eq!(
        restored.tables.find_task_by_tid(3),
        Some(restored.tasks[&3].0)
    );
    assert_eq!(
        restored
            .tables
            .thread_group_is_zombie(restored.thread_groups[&2]),
        Some(false)
    );
}

#[test]
fn test3_shared_clone_sighand_identity_survives_restore() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(
            &init.owner,
            ForkOptions {
                share_sighand: true,
                ..ForkOptions::default()
            },
            &thread,
        )
        .unwrap();

    let usr1_act = KernelSigAction {
        handler: 0x0050_0000,
        flags: SA_RESTART,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tables
        .sigaction(init.thread_group, SIGUSR1, Some(usr1_act), &thread)
        .unwrap();
    // Both groups see SIGUSR1 handler before snapshot.
    assert_eq!(
        tables.sigaction(child.thread_group, SIGUSR1, None, &thread),
        Ok(usr1_act)
    );

    let live_owners = [(init.task, &init.owner), (child.task, &child.owner)];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    // Deduplicated: both ThreadGroups reference the single SignalHandlersSnapshot!
    assert_eq!(snap.signal_handlers.len(), 1);
    assert_eq!(snap.thread_groups[0].sighand_id, 0);
    assert_eq!(snap.thread_groups[1].sighand_id, 0);

    let decoded = TaskTreeSnapshot::decode(&snap.encode()).unwrap();
    assert_eq!(decoded, snap);

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    let rt = &restored.tables;
    let tg_a = restored.thread_groups[&1];
    let tg_b = restored.thread_groups[&2];

    // Both restored groups see restored SIGUSR1 handler.
    assert_eq!(rt.sigaction(tg_a, SIGUSR1, None, &thread), Ok(usr1_act));
    assert_eq!(rt.sigaction(tg_b, SIGUSR1, None, &thread), Ok(usr1_act));

    // Mutating SIGUSR2 on group A MUST immediately be visible on group B!
    let usr2_act = KernelSigAction {
        handler: 0x0060_0000,
        flags: SA_SIGINFO,
        restorer: 0x0060_1000,
        mask: SigSet::of(SIGUSR1),
    };
    rt.sigaction(tg_a, SIGUSR2, Some(usr2_act), &thread)
        .unwrap();
    assert_eq!(
        rt.sigaction(tg_b, SIGUSR2, None, &thread),
        Ok(usr2_act),
        "shared CLONE_SIGHAND identity must survive snapshot/restore"
    );
}

#[test]
fn test4_adversarial_validation_and_corrupt_codec() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let live_owners = [(init.task, &init.owner), (child.task, &child.owner)];
    let valid = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    let valid_bytes = valid.encode();

    // 1. Bad magic.
    let mut bad_magic = valid_bytes.clone();
    bad_magic[..8].copy_from_slice(b"RVPT0001");
    assert_eq!(
        TaskTreeSnapshot::decode(&bad_magic),
        Err(TaskTreeSnapshotError::InvalidMagic)
    );

    // 2. Truncated buffers.
    for cut in [0, 4, 8, 32, 59, 60, valid_bytes.len() - 1] {
        assert_eq!(
            TaskTreeSnapshot::decode(&valid_bytes[..cut]),
            Err(TaskTreeSnapshotError::Truncated),
            "truncation at {cut} must return Truncated"
        );
    }

    // 3. Trailing bytes.
    let mut trailing = valid_bytes.clone();
    trailing.extend_from_slice(&[0xDE, 0xAD]);
    assert_eq!(
        TaskTreeSnapshot::decode(&trailing),
        Err(TaskTreeSnapshotError::TrailingBytes(2))
    );

    // 4. Oversized counts (`u32::MAX`) in header — must fail with BoundExceeded without OOM!
    for offset in [48usize, 52, 56] {
        let mut huge = valid_bytes.clone();
        huge[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            matches!(
                TaskTreeSnapshot::decode(&huge),
                Err(TaskTreeSnapshotError::BoundExceeded { .. })
            ),
            "u32::MAX count at header offset {offset} must return BoundExceeded"
        );
    }

    // 5. Duplicate TGID.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].tgid = 1;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 6. Duplicate TID.
    {
        let mut bad = valid.clone();
        bad.tasks[1].tid = 1;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 7. Missing init_tgid.
    {
        let mut bad = valid.clone();
        bad.init_tgid = 99;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 8. init_tgid with non-zero parent_tgid.
    {
        let mut bad = valid.clone();
        bad.thread_groups[0].parent_tgid = 2;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 9. init_tgid as Zombie.
    {
        let mut bad = valid.clone();
        bad.thread_groups[0].lifecycle = ThreadGroupLifecycleSnapshot::Zombie { wait_status: 0 };
        bad.thread_groups[0].member_tids.clear();
        bad.thread_groups[0].child_tgids.clear();
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 10. Parent-child cycle (2-node cycle: tgid 2 -> parent 3, tgid 3 -> parent 2).
    {
        let mut bad = valid.clone();
        let mut tg3 = bad.thread_groups[1].clone();
        tg3.tgid = 3;
        tg3.parent_tgid = 2;
        tg3.member_tids = vec![3];
        tg3.child_tgids = vec![2];
        bad.thread_groups[1].parent_tgid = 3;
        bad.thread_groups[1].child_tgids = vec![3];
        bad.thread_groups[0].child_tgids.clear();
        bad.thread_groups.push(tg3);
        let mut t3 = bad.tasks[1].clone();
        t3.tid = 3;
        t3.tgid = 3;
        bad.tasks.push(t3);
        bad.next_tid = 10;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 11. Dangling parent_tgid.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].parent_tgid = 777;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 12. Dangling sighand_id.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].sighand_id = 42;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 13. Invalid signal numbers (0, 65, SIGKILL/SIGSTOP in actions).
    for bad_sig in [0, 65, SIGKILL, SIGSTOP] {
        let mut bad = valid.clone();
        bad.signal_handlers = vec![SignalHandlersSnapshot {
            sighand_id: 0,
            actions: vec![(bad_sig, PlainSigAction::default_action())],
        }];
        assert!(
            matches!(bad.validate(), Err(TaskTreeSnapshotError::Validation(_))),
            "signal {bad_sig} in actions must be rejected"
        );
    }
    for bad_sig in [0, 65] {
        let mut bad = valid.clone();
        bad.thread_groups[0].group_pending.push(QueuedSigInfo {
            signo: bad_sig,
            ..QueuedSigInfo::default()
        });
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        let mut bad2 = valid.clone();
        bad2.tasks[0].task_pending.push(QueuedSigInfo {
            signo: bad_sig,
            ..QueuedSigInfo::default()
        });
        assert!(matches!(
            bad2.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 14. next_tid <= max(tgid, tid).
    {
        let mut bad = valid.clone();
        bad.next_tid = 2;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 15. Live ThreadGroup with 0 live tasks.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].member_tids.clear();
        bad.tasks.pop();
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 16. Zombie ThreadGroup with >0 live tasks.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].lifecycle = ThreadGroupLifecycleSnapshot::Zombie { wait_status: 0 };
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // 17. Capture refuses missing live task owner and duplicate owner.
    assert!(matches!(
        tables.capture_task_tree_snapshot(&thread, &[(init.task, &init.owner)], |_, _| {
            TaskResourceIds::default()
        }),
        Err(TaskTreeSnapshotError::MissingTaskOwner { tid: 2, tgid: 2 })
    ));
    assert!(matches!(
        tables.capture_task_tree_snapshot(
            &thread,
            &[(init.task, &init.owner), (init.task, &init.owner)],
            |_, _| TaskResourceIds::default()
        ),
        Err(TaskTreeSnapshotError::DuplicateTaskOwner { tid: 1 })
    ));

    // 18. Capture refuses job-control stopped group and exiting group.
    tables.notify_group_stopped(child.thread_group, SIGSTOP, &thread);
    assert!(matches!(
        tables.capture_task_tree_snapshot(&thread, &live_owners, |_, _| {
            TaskResourceIds::default()
        }),
        Err(TaskTreeSnapshotError::UnsupportedState { tgid: 2, .. })
    ));
    tables.notify_group_continued(child.thread_group, &thread);
    tables.initiate_group_exit_status(child.thread_group, ExitStatus::Normal(1));
    assert!(matches!(
        tables.capture_task_tree_snapshot(&thread, &live_owners, |_, _| {
            TaskResourceIds::default()
        }),
        Err(TaskTreeSnapshotError::UnsupportedState { tgid: 2, .. })
    ));

    // Suppress unused import warnings if any helper was only used in assertions.
    let _ = (SIGCHLD, SS_DISABLE, RestartRecord::default());
}

#[test]
fn test5_slot_zero_resource_ids_and_process_group_ops() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Must-Fix 5: Slot 0 (`Handle::from_raw_parts(0, 1)`) must NOT collide with `Handle::INVALID` (0).
    let slot0_handles = TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(0, 1),
        fd_table: Handle::<FdTable>::from_raw_parts(0, 1),
        fs_context: Handle::INVALID,
        ..TaskHandleSet::default()
    };
    let ids = TaskResourceIds::from_handle_set(slot0_handles);
    assert_eq!(ids.address_space_id, 1);
    assert_eq!(ids.fd_table_id, 1);
    assert_eq!(ids.fs_context_id, 0);

    let init = tables.spawn_init_process(&thread, slot0_handles).unwrap();
    let child_a = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let child_b = tables
        .fork_process(&child_a.owner, ForkOptions::default(), &thread)
        .unwrap();
    // Put child_a and child_b in pgid = child_a.tgid (2) within init's session (1).
    assert_eq!(tables.set_pgid(child_a.thread_group, 0), Ok(2));
    assert_eq!(tables.set_pgid(child_b.thread_group, 2), Ok(2));

    let live_owners = [
        (init.task, &init.owner),
        (child_a.task, &child_a.owner),
        (child_b.task, &child_b.owner),
    ];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    let decoded = TaskTreeSnapshot::decode(&snap.encode()).unwrap();

    let mut restored_ids = HashMap::new();
    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |tid, r_ids| {
            restored_ids.insert(tid, r_ids);
            TaskHandleSet {
                address_space: if r_ids.address_space_id != 0 {
                    Handle::<AddressSpace>::from_raw_parts(r_ids.address_space_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                fd_table: if r_ids.fd_table_id != 0 {
                    Handle::<FdTable>::from_raw_parts(r_ids.fd_table_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                fs_context: if r_ids.fs_context_id != 0 {
                    Handle::<FsContext>::from_raw_parts(r_ids.fs_context_id - 1, 1)
                } else {
                    Handle::INVALID
                },
                ..TaskHandleSet::default()
            }
        },
    )
    .unwrap();
    assert_eq!(restored_ids[&1], ids);
    let rt = &restored.tables;
    let restored_init_handles = rt.task_handles(&thread, restored.tasks[&1].0).unwrap();
    assert_eq!(
        restored_init_handles.address_space,
        Handle::<AddressSpace>::from_raw_parts(0, 1)
    );
    assert_eq!(
        restored_init_handles.fd_table,
        Handle::<FdTable>::from_raw_parts(0, 1)
    );
    assert!(restored_init_handles.fs_context.is_invalid());

    // Nit 3: Verify `kill_process_group` and `set_sid` work on the restored process tree.
    let delivered = rt
        .kill_process_group(2, SIGUSR1, make_siginfo(SIGUSR1, -1, 0x77), &thread)
        .unwrap();
    assert_eq!(delivered, 2);
    assert!(rt.has_deliverable_signal(&restored.tasks[&2].1, &thread));
    assert!(rt.has_deliverable_signal(&restored.tasks[&3].1, &thread));
    assert!(!rt.has_deliverable_signal(&restored.tasks[&1].1, &thread));

    // child_b (tgid 3) is NOT a process group leader (pgid == 2), so set_sid() succeeds!
    assert_eq!(rt.set_sid(restored.thread_groups[&3]), Ok(3));
    assert_eq!(
        rt.thread_group_pgid_sid(restored.thread_groups[&3]),
        Some((3, 3))
    );
    // child_a (tgid 2) IS a process group leader (pgid == 2), so set_sid() fails with EPERM.
    assert!(rt.set_sid(restored.thread_groups[&2]).is_err());
}

#[test]
fn test6_must_fix_and_should_fix_validation_regressions() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let mut child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let live_owners = [(init.task, &init.owner), (child.task, &child.owner)];
    let valid = tables
        .capture_task_tree_snapshot(&thread, &live_owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();

    // Must-Fix 1: Cross-group PID/TID collision (tg2 is Zombie, tg3 has worker tid == 2).
    {
        let mut bad = valid.clone();
        // Make tg2 a zombie (no tasks).
        bad.thread_groups[1].lifecycle = ThreadGroupLifecycleSnapshot::Zombie { wait_status: 0 };
        bad.thread_groups[1].member_tids.clear();
        // Add tg3 (alive, leader tid 3 + worker tid 2 colliding with tg2's tgid!).
        let mut tg3 = valid.thread_groups[1].clone();
        tg3.tgid = 3;
        tg3.pgid = 3;
        tg3.sid = 1;
        tg3.member_tids = vec![3, 2];
        bad.thread_groups[0].child_tgids.push(3);
        bad.thread_groups.push(tg3);
        let mut t3 = valid.tasks[1].clone();
        t3.tid = 3;
        t3.tgid = 3;
        let mut t_collide = valid.tasks[1].clone();
        t_collide.tid = 2;
        t_collide.tgid = 3;
        bad.tasks = vec![valid.tasks[0].clone(), t3, t_collide];
        bad.next_tid = 10;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // Must-Fix 2: Invalid pgid / sid (0, > FUTEX_TID_MASK, >= next_tid).
    for (pgid, sid) in [
        (0, 1),
        (1, 0),
        (FUTEX_TID_MASK + 1, 1),
        (1, FUTEX_TID_MASK + 1),
        (valid.next_tid, 1),
        (1, valid.next_tid),
    ] {
        let mut bad = valid.clone();
        bad.thread_groups[1].pgid = pgid;
        bad.thread_groups[1].sid = sid;
        assert!(
            matches!(bad.validate(), Err(TaskTreeSnapshotError::Validation(_))),
            "pgid={pgid}, sid={sid} must be rejected"
        );
    }

    // Must-Fix 4: RestartRecord raw pinned handles, unknown flags, invalid clock_id.
    {
        // Reject non-invalid pinned_wait_queue, pinned_fd0, pinned_fd1 in validate().
        let mut bad_wq = valid.clone();
        bad_wq.tasks[1].restart.pinned_wait_queue = Handle::<WaitQueue>::from_raw_parts(0, 1);
        assert!(matches!(
            bad_wq.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        let mut bad_fd0 = valid.clone();
        bad_fd0.tasks[1].restart.pinned_fd0 = Handle::<FileDescription>::from_raw_parts(1, 1);
        assert!(matches!(
            bad_fd0.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        let mut bad_fd1 = valid.clone();
        bad_fd1.tasks[1].restart.pinned_fd1 = Handle::<FileDescription>::from_raw_parts(2, 1);
        assert!(matches!(
            bad_fd1.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        // Reject unknown flags bit.
        let mut bad_flags = valid.clone();
        bad_flags.tasks[1].restart.flags = RESTART_FLAG_ACTIVE | (1 << 31);
        assert!(matches!(
            bad_flags.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        // Reject invalid clock_id when RESTART_FLAG_DEADLINE_ARMED is set.
        let mut bad_clk = valid.clone();
        bad_clk.tasks[1].restart.flags = RESTART_FLAG_ACTIVE | RESTART_FLAG_DEADLINE_ARMED;
        bad_clk.tasks[1].restart.clock_id = 999;
        assert!(matches!(
            bad_clk.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        // Capture also refuses non-invalid pinned handles in RestartRecord.
        tables
            .restart_record_mut(&mut child.owner)
            .pinned_wait_queue = Handle::<WaitQueue>::from_raw_parts(0, 1);
        let live_owners_ref = [(init.task, &init.owner), (child.task, &child.owner)];
        assert!(matches!(
            tables.capture_task_tree_snapshot(&thread, &live_owners_ref, |_, h| {
                TaskResourceIds::from_handle_set(h)
            }),
            Err(TaskTreeSnapshotError::UnsupportedState { tgid: 2, .. })
        ));
        tables.restart_record_mut(&mut child.owner).clear();
    }

    // Should-Fix 1: Pending SIGKILL and duplicate standard signals rejected in validate().
    {
        let mut bad_kill_g = valid.clone();
        bad_kill_g.thread_groups[0]
            .group_pending
            .push(QueuedSigInfo {
                signo: SIGKILL,
                ..QueuedSigInfo::default()
            });
        assert!(matches!(
            bad_kill_g.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        let mut bad_kill_t = valid.clone();
        bad_kill_t.tasks[0].task_pending.push(QueuedSigInfo {
            signo: SIGKILL,
            ..QueuedSigInfo::default()
        });
        assert!(matches!(
            bad_kill_t.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        let mut bad_dup_std = valid.clone();
        bad_dup_std.tasks[0].task_pending.push(QueuedSigInfo {
            signo: SIGUSR1,
            ..QueuedSigInfo::default()
        });
        bad_dup_std.tasks[0].task_pending.push(QueuedSigInfo {
            signo: SIGUSR1,
            ..QueuedSigInfo::default()
        });
        assert!(matches!(
            bad_dup_std.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));

        // Duplicate RT signals (>= 32) ARE allowed.
        let mut ok_dup_rt = valid.clone();
        ok_dup_rt.tasks[0].task_pending.push(QueuedSigInfo {
            signo: 40,
            ..QueuedSigInfo::default()
        });
        ok_dup_rt.tasks[0].task_pending.push(QueuedSigInfo {
            signo: 40,
            ..QueuedSigInfo::default()
        });
        assert_eq!(ok_dup_rt.validate(), Ok(()));
    }

    // Should-Fix 2: Invalid sigaltstack_flags and has_saved_sigmask rejected.
    for bad_flags in [SS_ONSTACK, 0x1234] {
        let mut bad = valid.clone();
        bad.tasks[0].private_state.sigaltstack_flags = bad_flags;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }
    {
        let mut bad = valid.clone();
        bad.tasks[0].private_state.has_saved_sigmask = 2;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // Should-Fix 4: Extra/unmatched handle in live_owners rejected by capture.
    {
        let other_tables = TaskTables::new(Arc::clone(&domain)).unwrap();
        let f1 = other_tables
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let f2 = other_tables
            .fork_process(&f1.owner, ForkOptions::default(), &thread)
            .unwrap();
        let f3 = other_tables
            .fork_process(&f2.owner, ForkOptions::default(), &thread)
            .unwrap();
        // `f3.task` has a distinct raw slot index not present in `tables`.
        let extra_owners = [
            (init.task, &init.owner),
            (child.task, &child.owner),
            (f3.task, &f3.owner),
        ];
        assert!(matches!(
            tables.capture_task_tree_snapshot(&thread, &extra_owners, |_, h| {
                TaskResourceIds::from_handle_set(h)
            }),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // Should-Fix 5: Mismatched address_space_id within same ThreadGroup rejected.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].member_tids.push(3);
        let mut worker = bad.tasks[1].clone();
        worker.tid = 3;
        worker.tgid = 2;
        worker.resources.address_space_id = 99;
        bad.tasks.push(worker);
        bad.next_tid = 10;
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // Nit 1: Unreferenced SignalHandlersSnapshot entry rejected.
    {
        let mut bad = valid.clone();
        bad.signal_handlers.push(SignalHandlersSnapshot {
            sighand_id: 99,
            actions: Vec::new(),
        });
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }

    // Nit 2: Non-empty group_pending on Zombie rejected.
    {
        let mut bad = valid.clone();
        bad.thread_groups[1].lifecycle = ThreadGroupLifecycleSnapshot::Zombie { wait_status: 0 };
        bad.thread_groups[1].member_tids.clear();
        bad.thread_groups[1].group_pending.push(QueuedSigInfo {
            signo: SIGUSR1,
            ..QueuedSigInfo::default()
        });
        bad.tasks.pop();
        assert!(matches!(
            bad.validate(),
            Err(TaskTreeSnapshotError::Validation(_))
        ));
    }
}

#[test]
fn test7_deep_chain_linear_validation_and_raised_max_rt_pending() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Should-Fix 3: Raised max_rt_pending (> DEFAULT_MAX_RT_PENDING = 1024) round-trips cleanly!
    const RT_COUNT: usize = 1100;
    tables.set_max_rt_pending(2048);
    let mut init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    // Block RT signal 40 so all 1100 queued instances stay pending.
    tables
        .sigprocmask(&mut init.owner, SIG_BLOCK, Some(SigSet::of(40)))
        .unwrap();
    for i in 0..RT_COUNT {
        tables
            .queue_task_signal(
                init.task,
                40,
                make_siginfo(40, i as i32, (i & 0xff) as u8),
                &thread,
            )
            .unwrap();
    }
    let snap = tables
        .capture_task_tree_snapshot(&thread, &[(init.task, &init.owner)], |_, h| {
            TaskResourceIds::from_handle_set(h)
        })
        .unwrap();
    assert_eq!(snap.tasks[0].task_pending.len(), RT_COUNT);

    let decoded = TaskTreeSnapshot::decode(&snap.encode()).unwrap();
    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    assert!(restored.tables.max_rt_pending() >= RT_COUNT as u32);
    let mut restored_tasks = restored.tasks;
    let (_, r_owner) = restored_tasks.get_mut(&1).unwrap();
    restored.tables.set_blocked_mask(r_owner, SigSet::EMPTY);
    let mut count = 0usize;
    while restored
        .tables
        .dequeue_deliverable_signal(r_owner, &thread)
        .is_some()
    {
        count += 1;
    }
    assert_eq!(count, RT_COUNT);

    // Must-Fix 3: O(N) deep-chain validation (8,192 nodes) completes quickly without O(N^2) blowup
    // and rejects a cycle at the tail cleanly.
    const CHAIN_LEN: u32 = 8_192;
    let base_tg = snap.thread_groups[0].clone();
    let base_task = snap.tasks[0].clone();
    let mut chain = TaskTreeSnapshot {
        init_tgid: 1,
        next_tid: CHAIN_LEN + 1,
        sandbox_epoch: 1,
        snapshot_clocks: snap.snapshot_clocks,
        signal_handlers: snap.signal_handlers.clone(),
        thread_groups: Vec::with_capacity(CHAIN_LEN as usize),
        tasks: Vec::with_capacity(CHAIN_LEN as usize),
    };
    for id in 1..=CHAIN_LEN {
        let mut tg = base_tg.clone();
        tg.tgid = id;
        tg.parent_tgid = if id == 1 { 0 } else { id - 1 };
        tg.pgid = 1;
        tg.sid = 1;
        tg.group_pending.clear();
        tg.member_tids = vec![id];
        tg.child_tgids = if id == CHAIN_LEN {
            Vec::new()
        } else {
            vec![id + 1]
        };
        chain.thread_groups.push(tg);

        let mut t = base_task.clone();
        t.tid = id;
        t.tgid = id;
        t.task_pending.clear();
        chain.tasks.push(t);
    }
    assert_eq!(chain.validate(), Ok(()));

    // Introduce a cycle at the tail (node 2 -> parent = CHAIN_LEN) and verify rejection.
    chain.thread_groups[1].parent_tgid = CHAIN_LEN;
    chain.thread_groups[0].child_tgids.clear();
    chain.thread_groups[(CHAIN_LEN - 1) as usize]
        .child_tgids
        .push(2);
    assert!(matches!(
        chain.validate(),
        Err(TaskTreeSnapshotError::Validation(_))
    ));
}

#[test]
fn fp_ext_state_fork_clone_exit_and_rvpt0003_codec() {
    use rvisor_kernel_task::{FpExtState, MAX_FP_EXT_TAIL_BYTES};

    let _host = common::test_host();

    // TaskFpState MUST remain 528 bytes (zero column bloat on arm64 / FXSAVE-only hosts).
    assert_eq!(core::mem::size_of::<TaskFpState>(), 528);

    let domain = Arc::new(QuiescenceDomain::new());
    let thread = domain.register();
    let tables = TaskTables::new(Arc::clone(&domain)).unwrap();

    let mut init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    // Fresh task occupies 0 entries in the out-of-line fp_ext map.
    assert_eq!(tables.fp_ext_entry_count(), 0);
    assert_eq!(tables.fp_ext_state(&init.owner), None);

    // Install AVX-512 extended state (2688 - 512 = 2176 byte tail, XCR0 = 0xe7).
    let mut avx512_tail = vec![0u8; 2176];
    avx512_tail[0..8].copy_from_slice(&0xe7u64.to_le_bytes()); // XSTATE_BV
    for (i, b) in avx512_tail[64..].iter_mut().enumerate() {
        *b = ((i * 37 + 11) & 0xff) as u8;
    }
    let init_ext = FpExtState {
        feature_mask: 0xe7,
        tail: avx512_tail,
    };
    tables.set_fp_ext_state(&mut init.owner, Some(init_ext.clone()));
    assert_eq!(tables.fp_ext_entry_count(), 1);
    assert_eq!(tables.fp_ext_state(&init.owner), Some(init_ext.clone()));

    // `fork_process` copies fp_ext_state to the child.
    let mut forked = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(tables.fp_ext_entry_count(), 2);
    assert_eq!(tables.fp_ext_state(&forked.owner), Some(init_ext.clone()));

    // `clone_thread_with_options` copies fp_ext_state to the cloned thread.
    let mut cloned = tables
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    assert_eq!(tables.fp_ext_entry_count(), 3);
    assert_eq!(tables.fp_ext_state(&cloned.owner), Some(init_ext.clone()));

    // Give the forked child a distinct AVX-only tail (832 - 512 = 320 bytes, XCR0 = 0x7),
    // and clear the cloned thread's fp_ext (simulating execve / clean state).
    let mut avx_tail = vec![0u8; 320];
    avx_tail[0..8].copy_from_slice(&0x7u64.to_le_bytes());
    for (i, b) in avx_tail[64..].iter_mut().enumerate() {
        *b = ((i * 19 + 3) & 0xff) as u8;
    }
    let child_ext = FpExtState {
        feature_mask: 0x7,
        tail: avx_tail,
    };
    tables.set_fp_ext_state(&mut forked.owner, Some(child_ext.clone()));
    tables.clear_fp_ext_state(&mut cloned.owner);
    assert_eq!(tables.fp_ext_entry_count(), 2);
    assert_eq!(tables.fp_ext_state(&cloned.owner), None);

    // Capture RVPT0005 snapshot, encode/decode, and restore into fresh TaskTables.
    let owners = [
        (init.task, &init.owner),
        (forked.task, &forked.owner),
        (cloned.task, &cloned.owner),
    ];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &owners, |_, h| TaskResourceIds::from_handle_set(h))
        .unwrap();
    let bytes = snap.encode();
    assert_eq!(&bytes[..8], b"RVPT0005");

    let decoded = TaskTreeSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded, snap);

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    assert_eq!(restored.tables.fp_ext_entry_count(), 2);
    assert_eq!(
        restored.tables.fp_ext_state(&restored.tasks[&init.tid].1),
        Some(init_ext)
    );
    assert_eq!(
        restored.tables.fp_ext_state(&restored.tasks[&forked.tid].1),
        Some(child_ext)
    );
    assert_eq!(
        restored.tables.fp_ext_state(&restored.tasks[&cloned.tid].1),
        None
    );

    // Reject legacy RVPT0004, RVPT0003, and RVPT0002 magics.
    for old_magic in [b"RVPT0004", b"RVPT0003", b"RVPT0002"] {
        let mut legacy = bytes.clone();
        legacy[..8].copy_from_slice(old_magic);
        assert_eq!(
            TaskTreeSnapshot::decode(&legacy),
            Err(TaskTreeSnapshotError::InvalidMagic)
        );
    }

    // Reject truncated RVPT0004 payload.
    assert_eq!(
        TaskTreeSnapshot::decode(&bytes[..bytes.len() - 5]),
        Err(TaskTreeSnapshotError::Truncated)
    );

    // Reject empty or < 64-byte fp_ext tail and feature_mask == 0 when Some.
    for short_len in [0usize, 7, 63] {
        let mut bad_short = snap.clone();
        bad_short.tasks[0].fp_ext = Some(FpExtState {
            feature_mask: 0x7,
            tail: vec![0x7u8; short_len],
        });
        assert!(
            matches!(
                bad_short.validate(),
                Err(TaskTreeSnapshotError::Validation(_))
            ),
            "expected Validation error for short fp_ext tail len={short_len}"
        );
    }
    let mut bad_zero_mask = snap.clone();
    bad_zero_mask.tasks[0].fp_ext = Some(FpExtState {
        feature_mask: 0,
        tail: vec![0xaa; 320],
    });
    assert!(matches!(
        bad_zero_mask.validate(),
        Err(TaskTreeSnapshotError::Validation(_))
    ));

    // Reject oversized fp_ext tail (> MAX_FP_EXT_TAIL_BYTES).
    let mut bad_big = snap.clone();
    bad_big.tasks[0].fp_ext = Some(FpExtState {
        feature_mask: 0xe7,
        tail: vec![0xaa; MAX_FP_EXT_TAIL_BYTES + 1],
    });
    assert!(matches!(
        bad_big.validate(),
        Err(TaskTreeSnapshotError::BoundExceeded { .. })
    ));

    // Task exit/teardown removes fp_ext entries (zero leak!).
    let _ = tables.exit_task(cloned.owner, 0, &thread);
    let _ = tables.exit_task(forked.owner, 0, &thread);
    assert_eq!(tables.fp_ext_entry_count(), 1);
    let _ = tables.exit_task(init.owner, 0, &thread);
    assert_eq!(tables.fp_ext_entry_count(), 0);
}

#[test]
fn rvpt_snapshot_preserves_and_validates_ptrace_resume_sig() {
    use rvisor_kernel_abi::signal::{SIGKILL, SIGTSTP, SIGUSR1};
    use rvisor_kernel_task::GroupStop;

    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::with_config(Arc::clone(&domain), TableConfig::small()).unwrap();

    let init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let child = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();

    // Child enters a ptrace stop and tracer resumes it with SIGUSR1, recording the
    // substitute signal on the child before the child consumes it.
    tables.ptrace_traceme(child.thread_group).unwrap();
    let trap = tables.ptrace_prepare_exec_stop(child.thread_group).unwrap();
    assert_eq!(
        tables.enter_task_group_stop(child.thread_group, child.task, trap, false, &thread),
        GroupStop::Started
    );
    tables
        .ptrace_cont(
            init.thread_group,
            child.thread_group,
            SIGUSR1,
            false,
            &thread,
        )
        .unwrap();
    assert_eq!(tables.ptrace_resume_sig(&child.owner), SIGUSR1);

    // Capture, encode, decode, and restore RVPT0004.
    let owners = [(init.task, &init.owner), (child.task, &child.owner)];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &owners, |_, h| TaskResourceIds::from_handle_set(h))
        .unwrap();
    let bytes = snap.encode();
    let decoded = TaskTreeSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded, snap);

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    let (_, restored_child) = &restored.tasks[&child.tid];
    let (_, restored_init) = &restored.tasks[&init.tid];
    assert_eq!(restored.tables.ptrace_resume_sig(restored_init), 0);
    assert_eq!(restored.tables.ptrace_resume_sig(restored_child), SIGUSR1);
    let delivered = restored
        .tables
        .resolve_ptrace_substitute_signal(restored_child, &thread)
        .expect("restored substitute SIGUSR1 must resolve directly");
    assert_eq!(delivered.signo, SIGUSR1);
    assert_eq!(restored.tables.ptrace_resume_sig(restored_child), 0);

    // Validation rejects out-of-range and SIGKILL ptrace_resume_sig.
    for bad in [-1, 65, SIGKILL] {
        let mut invalid = snap.clone();
        invalid.tasks[1].ptrace_resume_sig = bad;
        assert!(
            matches!(
                invalid.validate(),
                Err(TaskTreeSnapshotError::Validation(_))
            ),
            "expected Validation error for ptrace_resume_sig={bad}"
        );
    }

    // Capture refuses a live task with pending ptrace SIGKILL.
    tables.clear_ptrace_resume_sig(&child.owner);
    let trap2 = tables.ptrace_prepare_exec_stop(child.thread_group).unwrap();
    assert_eq!(
        tables.enter_task_group_stop(child.thread_group, child.task, trap2, false, &thread),
        GroupStop::Started
    );
    tables
        .ptrace_cont(
            init.thread_group,
            child.thread_group,
            SIGKILL,
            false,
            &thread,
        )
        .unwrap();
    assert!(matches!(
        tables.capture_task_tree_snapshot(&thread, &owners, |_, h| {
            TaskResourceIds::from_handle_set(h)
        }),
        Err(TaskTreeSnapshotError::UnsupportedState { .. })
    ));

    // Clean up pending substitute signal with SIGTSTP blocked -> requeue check.
    tables.clear_ptrace_resume_sig(&child.owner);
    let trap3 = tables.ptrace_prepare_exec_stop(child.thread_group).unwrap();
    assert_eq!(
        tables.enter_task_group_stop(child.thread_group, child.task, trap3, false, &thread),
        GroupStop::Started
    );
    tables
        .ptrace_cont(
            init.thread_group,
            child.thread_group,
            SIGTSTP,
            true,
            &thread,
        )
        .unwrap();
    assert_eq!(tables.ptrace_resume_sig(&child.owner), SIGTSTP);

    let _ = tables.exit_task(child.owner, 0, &thread);
    let _ = tables.exit_task(init.owner, 0, &thread);
}

#[test]
fn task_credentials_and_groups_inherit_cleanup_and_rvpt0005_round_trip() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tables = TaskTables::with_config(Arc::clone(&domain), TableConfig::small()).unwrap();

    let mut init = tables
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    assert_eq!(tables.task_credentials(&init.owner), TaskCredentials::ROOT);
    assert!(tables.task_groups(init.task).is_empty());
    assert_eq!(tables.task_groups_entry_count(), 0);

    let creds = TaskCredentials {
        ruid: 1000,
        euid: 1001,
        suid: 1002,
        fsuid: 1001,
        rgid: 2000,
        egid: 2001,
        sgid: 2002,
        fsgid: 2001,
    };
    tables.set_task_credentials(&mut init.owner, creds);
    tables.set_task_groups(&mut init.owner, vec![10, 27, 100]);
    assert_eq!(tables.task_credentials(&init.owner), creds);
    assert_eq!(
        tables.task_credentials_by_handle(&thread, init.task),
        Some(creds)
    );
    assert_eq!(tables.task_groups(init.task), vec![10, 27, 100]);
    assert_eq!(tables.task_groups_entry_count(), 1);

    // Single-task legacy capture refuses non-root credentials / supplementary groups.
    assert!(
        tables
            .capture_process_snapshot_state(&thread, init.task)
            .is_err()
    );

    // Both fork and clone inherit credentials and supplementary groups.
    let forked = tables
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(tables.task_credentials(&forked.owner), creds);
    assert_eq!(tables.task_groups(forked.task), vec![10, 27, 100]);

    let cloned = tables
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    assert_eq!(tables.task_credentials(&cloned.owner), creds);
    assert_eq!(tables.task_groups(cloned.task), vec![10, 27, 100]);
    assert_eq!(tables.task_groups_entry_count(), 3);

    // Capture RVPT0005 snapshot, encode/decode, and restore.
    let owners = [
        (init.task, &init.owner),
        (forked.task, &forked.owner),
        (cloned.task, &cloned.owner),
    ];
    let snap = tables
        .capture_task_tree_snapshot(&thread, &owners, |_, h| TaskResourceIds::from_handle_set(h))
        .unwrap();
    let bytes = snap.encode();
    assert_eq!(&bytes[..8], b"RVPT0005");
    let decoded = TaskTreeSnapshot::decode(&bytes).unwrap();
    assert_eq!(decoded, snap);

    let restored = TaskTables::restore_task_tree_snapshot(
        Arc::clone(&domain),
        TableConfig::small(),
        &thread,
        &decoded,
        |_, _| TaskHandleSet::default(),
    )
    .unwrap();
    for tid in [init.tid, forked.tid, cloned.tid] {
        let (handle, owner) = &restored.tasks[&tid];
        assert_eq!(restored.tables.task_credentials(owner), creds);
        assert_eq!(restored.tables.task_groups(*handle), vec![10, 27, 100]);
    }
    assert_eq!(restored.tables.task_groups_entry_count(), 3);

    // Exiting tasks cleans up task_groups without leaks.
    let _ = tables.exit_task(cloned.owner, 0, &thread);
    assert_eq!(tables.task_groups_entry_count(), 2);
    let _ = tables.exit_task(forked.owner, 0, &thread);
    assert_eq!(tables.task_groups_entry_count(), 1);
    let _ = tables.exit_task(init.owner, 0, &thread);
    assert_eq!(tables.task_groups_entry_count(), 0);
}
