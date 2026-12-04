#![forbid(unsafe_code)]

//! Package F7 & F10 tests: multi-thread groups, fork/zombie/wait4, reparenting, and lifecycle races.

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_SIGINFO, SIGCHLD, SIGKILL, SIGSEGV, SIGSTOP, SIGUSR1, SIGUSR2, SigInfo,
    SigSet, SignalStack,
};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{AddressSpace, Credentials, FdTable, FsContext, Namespace};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain};
use rvisor_kernel_task::{
    CLD_EXITED, ExitStatus, ForkOptions, ROBUST_LIST_HEAD_SIZE, TaskHandleSet, TaskTables,
    ThreadCloneOptions, WAIT_FLAG_EXCLUSIVE, WCONTINUED, WNOHANG, WNOWAIT, WUNTRACED,
    WaitChildError, WaitChildResult, WaitKind, WaitResult, WakeKind, group_exit_signaled,
    wcoredump, wexitstatus, wifcontinued, wifexited, wifsignaled, wifstopped, wstatus_exited,
    wstatus_signaled, wstopsig, wtermsig,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

// ============================================================================
// 1. Package F7: Multi-Thread Groups (`clone_thread`, `tkill`/`tgkill`, group exit)
// ============================================================================

#[test]
fn f7_clone_thread_tkill_tgkill_and_group_exit() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    let shared_handles = TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(1, 1),
        fd_table: Handle::<FdTable>::from_raw_parts(2, 1),
        fs_context: Handle::<FsContext>::from_raw_parts(3, 1),
        credentials: Handle::<Credentials>::from_raw_parts(4, 1),
        namespace: Handle::<Namespace>::from_raw_parts(5, 1),
    };
    let mut leader = tasks
        .spawn_init_process(&main_thread, shared_handles)
        .unwrap();
    let tg = leader.thread_group;
    tasks.set_tls(&mut leader.owner, 0x1000_0000);
    tasks
        .set_robust_list(&mut leader.owner, 0x2000_0000, ROBUST_LIST_HEAD_SIZE)
        .unwrap();

    // Clone two worker threads with independent TLS, blocked masks, altstacks, clear/set_child_tid.
    let t1 = tasks
        .clone_thread_with_options(
            &leader.owner,
            ThreadCloneOptions {
                blocked_mask: Some(SigSet::of(SIGUSR2)),
                tls: 0x1000_1111,
                stack_sp: Some(0x7FFF_1000),
                sigaltstack: Some(SignalStack {
                    sp: 0x5000_0000,
                    flags: 0,
                    _pad: 0,
                    size: 16384,
                }),
                clear_child_tid: 0x6000_0010,
                set_child_tid: 0x6000_0014,
                ..ThreadCloneOptions::default()
            },
            &main_thread,
        )
        .unwrap();

    let t2 = tasks
        .clone_thread_with_options(
            &leader.owner,
            ThreadCloneOptions {
                blocked_mask: Some(SigSet::of(SIGUSR1)),
                tls: 0x1000_2222,
                stack_sp: Some(0x7FFF_2000),
                clear_child_tid: 0x6000_0020,
                ..ThreadCloneOptions::default()
            },
            &main_thread,
        )
        .unwrap();

    // Verify thread-group sharing and per-task isolation.
    assert_eq!(t1.thread_group, tg);
    assert_eq!(t2.thread_group, tg);
    assert_eq!(t1.tgid, leader.tgid);
    assert_eq!(t2.tgid, leader.tgid);
    assert_ne!(t1.tid, leader.tid);
    assert_ne!(t2.tid, leader.tid);
    assert_ne!(t1.tid, t2.tid);
    assert_eq!(
        tasks.task_handles(&main_thread, t1.task),
        Some(shared_handles)
    );
    assert_eq!(
        tasks.task_handles(&main_thread, t2.task),
        Some(shared_handles)
    );
    assert_eq!(tasks.tls(&leader.owner), 0x1000_0000);
    assert_eq!(tasks.tls(&t1.owner), 0x1000_1111);
    assert_eq!(tasks.tls(&t2.owner), 0x1000_2222);
    assert_eq!(tasks.general_regs(&t1.owner).sp, 0x7FFF_1000);
    assert_eq!(tasks.general_regs(&t1.owner).x[0], 0);
    assert_eq!(tasks.clear_child_tid(&t1.owner), 0x6000_0010);
    assert_eq!(tasks.set_child_tid(&t1.owner), 0x6000_0014);
    assert_eq!(
        tasks.get_robust_list(&t1.owner),
        (0, 0),
        "new thread starts with empty robust_list"
    );
    assert_eq!(tasks.blocked_mask(&t1.owner), SigSet::of(SIGUSR2));
    assert_eq!(tasks.blocked_mask(&t2.owner), SigSet::of(SIGUSR1));
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(3));
    assert_eq!(tasks.thread_group_tasks(tg).unwrap().len(), 3);

    // tgkill validates tgid match and delivers ONLY to target thread.
    assert_eq!(
        tasks.tgkill(
            leader.tgid + 99,
            t1.tid,
            SIGUSR1,
            SigInfo::default(),
            &main_thread
        ),
        Err(Errno::ESRCH)
    );
    assert_eq!(
        tasks.tgkill(leader.tgid, t1.tid, 0, SigInfo::default(), &main_thread),
        Ok(false)
    );
    assert_eq!(
        tasks.tgkill(
            leader.tgid,
            t1.tid,
            SIGUSR1,
            SigInfo::fault(SIGUSR1, 42, 0xCAFE),
            &main_thread
        ),
        Ok(true)
    );
    assert!(tasks.has_deliverable_signal(&t1.owner, &main_thread));
    assert!(!tasks.has_deliverable_signal(&leader.owner, &main_thread));
    assert!(!tasks.has_deliverable_signal(&t2.owner, &main_thread));
    let delivered = tasks
        .dequeue_deliverable_signal(&t1.owner, &main_thread)
        .unwrap();
    assert_eq!(delivered.signo, SIGUSR1);
    assert_eq!(delivered.info.code, 42);
    assert!(!delivered.from_group_queue);

    // tkill delivers to t2 (even while SIGUSR1 is blocked, SIGUSR2 is deliverable).
    assert_eq!(
        tasks.tkill(t2.tid, SIGUSR2, SigInfo::default(), &main_thread),
        Ok(true)
    );
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&t2.owner, &main_thread)
            .unwrap()
            .signo,
        SIGUSR2
    );

    // Non-last thread exit returns clear_child_tid, detaches from ThreadGroup,
    // does NOT zombie the group, and wakes a group-exit waiter once exit_group begins.
    let exit_t1 = tasks.exit_task_with_status(t1.owner, ExitStatus::Normal(0), &main_thread);
    assert!(!exit_t1.was_last_in_group);
    assert_eq!(exit_t1.clear_child_tid, 0x6000_0010);
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(2));
    assert_eq!(tasks.thread_group_is_zombie(tg), Some(false));
    assert!(tasks.find_task_by_tid(t1.tid).is_none());

    // Block t2 in WaitKind::Interruptible, then initiate_group_exit_status from leader
    // and wait_for_group_threads_exit until t2 exits!
    let t2_task = t2.task;
    let t2_tasks = Arc::clone(&tasks);
    let t2_domain = Arc::clone(&domain);
    let t2_join = thread::spawn(move || {
        let mut reg = t2_domain.register();
        let ticket = t2_tasks.prepare_wait(t2_task);
        let res =
            t2_tasks.wait_with_ticket(&t2.owner, &mut reg, ticket, WaitKind::Interruptible, None);
        assert_eq!(res, WaitResult::InterruptedBySignal);
        assert!(t2_tasks.is_group_exiting(tg));
        let ex = t2_tasks.exit_task_with_status(t2.owner, ExitStatus::Normal(0), &reg);
        assert!(!ex.was_last_in_group);
        assert_eq!(ex.clear_child_tid, 0x6000_0020);
    });

    while !tasks.waiters().is_in_interruptible_wait(t2_task) {
        thread::yield_now();
    }

    tasks.initiate_group_exit_status(tg, ExitStatus::Normal(77));
    assert_eq!(
        tasks
            .wait_for_group_threads_exit(&leader.owner, 1, &mut main_thread)
            .unwrap(),
        WaitResult::Woken
    );
    t2_join.join().unwrap();
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(1));

    // Last thread exits -> ThreadGroup becomes zombie with wstatus = (77 << 8).
    let last = tasks.exit_task_with_status(leader.owner, ExitStatus::Normal(0), &main_thread);
    assert!(last.was_last_in_group);
    assert_eq!(last.wait_status, wstatus_exited(77));
    assert_eq!(tasks.thread_group_is_zombie(tg), Some(true));
    assert_eq!(tasks.thread_group_wait_status(tg), Some(wstatus_exited(77)));

    // Cloning into a zombie ThreadGroup must fail.
    assert!(
        tasks
            .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .is_err()
    );

    // Verify SIGKILL wakes blocked siblings in a second thread group as well.
    let p_kill = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let kill_tg = p_kill.thread_group;
    let kill_sib = tasks
        .clone_thread(
            kill_tg,
            SigSet::of(SIGUSR1).union(SigSet::of(SIGUSR2)),
            &main_thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    let kill_sib_task = kill_sib.task;
    let k_tasks = Arc::clone(&tasks);
    let k_domain = Arc::clone(&domain);
    let k_join = thread::spawn(move || {
        let mut reg = k_domain.register();
        let ticket = k_tasks.prepare_wait(kill_sib_task);
        let res = k_tasks.wait_with_ticket(
            &kill_sib.owner,
            &mut reg,
            ticket,
            WaitKind::Interruptible,
            None,
        );
        assert_eq!(res, WaitResult::InterruptedBySignal);
        let delivered = k_tasks
            .dequeue_deliverable_signal(&kill_sib.owner, &reg)
            .expect("SIGKILL must be deliverable even when signals are masked");
        assert_eq!(delivered.signo, SIGKILL);
        let _ = k_tasks.exit_task(kill_sib.owner, 0, &reg);
    });
    while !tasks.waiters().is_in_interruptible_wait(kill_sib_task) {
        thread::yield_now();
    }
    tasks
        .queue_group_signal(kill_tg, SIGKILL, SigInfo::default(), &main_thread)
        .unwrap();
    k_join.join().unwrap();
    let _ = tasks.exit_task_with_status(
        p_kill.owner,
        ExitStatus::Signaled {
            signo: SIGKILL,
            core_dumped: false,
        },
        &main_thread,
    );

    let mut deferred = DeferredList::new();
    assert!(
        tasks
            .reap_thread_group(kill_tg, &main_thread, &mut deferred)
            .unwrap()
    );
    assert!(
        tasks
            .reap_thread_group(tg, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
}

// ============================================================================
// 2. Package F10 (Task Half): `fork_process`, Zombie, `wait4`, Reparenting, Subreaper
// ============================================================================

#[test]
fn f10_fork_zombie_wait4_reparenting_and_subreaper() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mut deferred = DeferredList::new();

    // Spawn PID 1 (init).
    let mut init = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let init_tg = init.thread_group;
    assert_eq!(tasks.init_thread_group(), init_tg);
    assert_eq!(tasks.thread_group_ppid(init_tg, &main_thread), Some(0));

    // Install a caught SIGCHLD handler on init so we observe SIGCHLD deliveries!
    tasks
        .sigaction(
            init_tg,
            SIGCHLD,
            Some(KernelSigAction {
                handler: 0x40_5000,
                flags: SA_SIGINFO,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &main_thread,
        )
        .unwrap();

    // No children yet -> wait_for_child returns ECHILD.
    assert_eq!(
        tasks.wait_for_child(&init.owner, -1, 0, &mut main_thread, &mut deferred),
        Err(WaitChildError::Errno(Errno::ECHILD))
    );
    // Invalid wait options -> EINVAL.
    assert_eq!(
        tasks.wait_for_child(&init.owner, -1, 0x8000, &mut main_thread, &mut deferred),
        Err(WaitChildError::Errno(Errno::EINVAL))
    );

    // Fork child1 (normal exit) and child2 (signal termination with core dump).
    tasks.general_regs_mut(&mut init.owner).x[0] = 0xDEAD;
    tasks.general_regs_mut(&mut init.owner).tpidr_el0 = 0x7777_0000;
    tasks
        .set_robust_list(&mut init.owner, 0x9000_0000, ROBUST_LIST_HEAD_SIZE)
        .unwrap();

    let c1 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    let c2 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &main_thread)
        .unwrap();

    assert_eq!(
        tasks.general_regs(&c1.owner).x[0],
        0,
        "fork child x0 must be 0"
    );
    assert_eq!(
        tasks.tls(&c1.owner),
        0x7777_0000,
        "fork inherits TLS by default"
    );
    assert_eq!(
        tasks.get_robust_list(&c1.owner),
        (0, 0),
        "fork clears robust_list"
    );
    assert_eq!(
        tasks.thread_group_ppid(c1.thread_group, &main_thread),
        Some(init.tgid)
    );
    assert_eq!(
        tasks.thread_group_pgid_sid(c1.thread_group),
        tasks.thread_group_pgid_sid(init_tg)
    );

    // Both alive -> WNOHANG returns Ok(None).
    assert_eq!(
        tasks.wait_for_child(&init.owner, -1, WNOHANG, &mut main_thread, &mut deferred),
        Ok(None)
    );
    assert_eq!(
        tasks.wait_for_child(
            &init.owner,
            c1.tgid as i32,
            WNOHANG,
            &mut main_thread,
            &mut deferred
        ),
        Ok(None)
    );

    // Job control: WUNTRACED + WCONTINUED on c1.
    tasks.notify_group_stopped(c1.thread_group, SIGSTOP, &main_thread);
    let stopped = tasks
        .wait_for_child(
            &init.owner,
            c1.tgid as i32,
            WNOHANG | WUNTRACED,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .expect("WUNTRACED must report stopped child");
    assert_eq!(stopped.pid, c1.tgid);
    assert!(wifstopped(stopped.wstatus));
    assert_eq!(wstopsig(stopped.wstatus), SIGSTOP);
    // Consumed once -> second WNOHANG | WUNTRACED returns Ok(None).
    assert_eq!(
        tasks.wait_for_child(
            &init.owner,
            c1.tgid as i32,
            WNOHANG | WUNTRACED,
            &mut main_thread,
            &mut deferred,
        ),
        Ok(None)
    );

    tasks.notify_group_continued(c1.thread_group, &main_thread);
    let cont = tasks
        .wait_for_child(
            &init.owner,
            c1.tgid as i32,
            WNOHANG | WCONTINUED,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .expect("WCONTINUED must report continued child");
    assert_eq!(cont.pid, c1.tgid);
    assert!(wifcontinued(cont.wstatus));

    // Drain any SIGCHLD from stop/continue before exit test.
    while tasks
        .dequeue_deliverable_signal(&init.owner, &main_thread)
        .is_some()
    {}

    // Put c2 into its own process group and test pid == 0 vs pid < -1!
    let c2_pgid = tasks.set_pgid(c2.thread_group, 0).unwrap();
    assert_eq!(c2_pgid, c2.tgid);
    assert_eq!(
        tasks.wait_for_child(
            &init.owner,
            -(c2_pgid as i32),
            WNOHANG,
            &mut main_thread,
            &mut deferred
        ),
        Ok(None)
    );

    // Exit c2 with signal termination (SIGSEGV + core dump).
    let ex2 = tasks.exit_task_with_status(
        c2.owner,
        ExitStatus::Signaled {
            signo: SIGSEGV,
            core_dumped: true,
        },
        &main_thread,
    );
    assert!(ex2.was_last_in_group);
    assert_eq!(ex2.wait_status, wstatus_signaled(SIGSEGV, true));

    // pid == 0 only matches init's pgid (c1), NOT c2!
    assert_eq!(
        tasks.wait_for_child(&init.owner, 0, WNOHANG, &mut main_thread, &mut deferred),
        Ok(None)
    );

    // WNOWAIT peeks c2 without reaping it!
    let peek = tasks
        .wait_for_child(
            &init.owner,
            -(c2_pgid as i32),
            WNOHANG | WNOWAIT,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .unwrap();
    assert_eq!(peek.pid, c2.tgid);
    assert!(wifsignaled(peek.wstatus));
    assert_eq!(wtermsig(peek.wstatus), SIGSEGV);
    assert!(wcoredump(peek.wstatus));
    assert_eq!(tasks.thread_group_is_zombie(c2.thread_group), Some(true));

    // Now reap c2 by specific pgid (`pid < -1`).
    let reaped2 = tasks
        .wait_for_child(
            &init.owner,
            -(c2_pgid as i32),
            0,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .unwrap();
    assert_eq!(reaped2, peek);
    assert!(!tasks.thread_groups_table().is_live(c2.thread_group));
    // No more children in c2_pgid -> ECHILD.
    assert_eq!(
        tasks.wait_for_child(
            &init.owner,
            -(c2_pgid as i32),
            WNOHANG,
            &mut main_thread,
            &mut deferred
        ),
        Err(WaitChildError::Errno(Errno::ECHILD))
    );

    // Verify SIGCHLD arrived at init!
    let sigchld = tasks
        .dequeue_deliverable_signal(&init.owner, &main_thread)
        .expect("init must receive SIGCHLD on child exit");
    assert_eq!(sigchld.signo, SIGCHLD);
    let si_pid = i32::from_le_bytes(sigchld.info.fields[0..4].try_into().unwrap());
    assert_eq!(si_pid as u32, c2.tgid);

    // Blocking wait4: spawn thread to exit c1 asynchronously while init blocks in wait_for_child(-1, 0).
    let c1_tgid = c1.tgid;
    let init_task = init.task;
    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let exiter = thread::spawn(move || {
        let reg = t_domain.register();
        while !t_tasks.waiters().is_in_interruptible_wait(init_task) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(10));
        let _ = t_tasks.exit_task_with_status(c1.owner, ExitStatus::Normal(42), &reg);
    });

    let reaped1 = tasks
        .wait_for_child(&init.owner, -1, 0, &mut main_thread, &mut deferred)
        .unwrap()
        .expect("blocking wait4 must wake and reap c1");
    exiter.join().unwrap();
    assert_eq!(reaped1.pid, c1_tgid);
    assert!(wifexited(reaped1.wstatus));
    assert_eq!(wexitstatus(reaped1.wstatus), 42);

    let sigchld1 = tasks
        .dequeue_deliverable_signal(&init.owner, &main_thread)
        .expect("init must receive SIGCHLD for c1");
    assert_eq!(sigchld1.signo, SIGCHLD);
    assert_eq!(sigchld1.info.code, CLD_EXITED);

    // ---- Reparenting to init (PID 1) ----
    // init -> mid_parent -> (alive_grandchild, already_zombie_grandchild)
    let mid = tasks
        .fork_process(&init.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    let gc_alive = tasks
        .fork_process(&mid.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    let gc_zombie = tasks
        .fork_process(&mid.owner, ForkOptions::default(), &main_thread)
        .unwrap();

    // Make gc_zombie exit BEFORE mid exits (mid never waits on it).
    let _ = tasks.exit_task_with_status(gc_zombie.owner, ExitStatus::Normal(11), &main_thread);
    assert_eq!(
        tasks.thread_group_is_zombie(gc_zombie.thread_group),
        Some(true)
    );

    // Now mid exits -> BOTH gc_alive AND gc_zombie must reparent to init (PID 1)!
    let _ = tasks.exit_task_with_status(mid.owner, ExitStatus::Normal(5), &main_thread);
    assert_eq!(
        tasks.thread_group_ppid(gc_alive.thread_group, &main_thread),
        Some(init.tgid)
    );
    assert_eq!(
        tasks.thread_group_ppid(gc_zombie.thread_group, &main_thread),
        Some(init.tgid)
    );

    // init reaps mid (5) and reparented gc_zombie (11)!
    let mut reaped_map = HashMap::new();
    for _ in 0..2 {
        let r = tasks
            .wait_for_child(&init.owner, -1, WNOHANG, &mut main_thread, &mut deferred)
            .unwrap()
            .expect("init must reap mid and reparented zombie grandchild");
        reaped_map.insert(r.pid, wexitstatus(r.wstatus));
    }
    assert_eq!(reaped_map.get(&mid.tgid), Some(&5));
    assert_eq!(reaped_map.get(&gc_zombie.tgid), Some(&11));

    // Now gc_alive exits -> init reaps it (22)!
    let _ = tasks.exit_task_with_status(gc_alive.owner, ExitStatus::Normal(22), &main_thread);
    let r_gc = tasks
        .wait_for_child(
            &init.owner,
            gc_alive.tgid as i32,
            0,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        r_gc,
        WaitChildResult {
            pid: gc_alive.tgid,
            wstatus: wstatus_exited(22),
            cpu: Default::default(),
        }
    );

    // ---- Subreaper (`PR_SET_CHILD_SUBREAPER`) ----
    // init -> subreaper (PR_SET_CHILD_SUBREAPER=1) -> middle -> leaf
    let subreaper = tasks
        .fork_process(&init.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    tasks
        .set_child_subreaper(subreaper.thread_group, true)
        .unwrap();
    assert_eq!(tasks.is_child_subreaper(subreaper.thread_group), Some(true));

    let middle = tasks
        .fork_process(&subreaper.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    let leaf = tasks
        .fork_process(&middle.owner, ForkOptions::default(), &main_thread)
        .unwrap();

    // middle exits -> leaf MUST reparent to `subreaper`, NOT init!
    let _ = tasks.exit_task_with_status(middle.owner, ExitStatus::Normal(3), &main_thread);
    assert_eq!(
        tasks.thread_group_ppid(leaf.thread_group, &main_thread),
        Some(subreaper.tgid)
    );
    // subreaper reaps middle, then leaf exits and subreaper reaps leaf.
    let r_mid = tasks
        .wait_for_child(
            &subreaper.owner,
            middle.tgid as i32,
            0,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .unwrap();
    assert_eq!(wexitstatus(r_mid.wstatus), 3);

    let _ = tasks.exit_task_with_status(leaf.owner, ExitStatus::Normal(99), &main_thread);
    let r_leaf = tasks
        .wait_for_child(
            &subreaper.owner,
            leaf.tgid as i32,
            0,
            &mut main_thread,
            &mut deferred,
        )
        .unwrap()
        .unwrap();
    assert_eq!(wexitstatus(r_leaf.wstatus), 99);

    // Subreaper inherited init's caught SIGCHLD handler via fork_process, so verify
    // it received SIGCHLD for its children/reparented grandchild and drain it before
    // testing blocking wait_for_child interruption!
    let sub_chld = tasks
        .dequeue_deliverable_signal(&subreaper.owner, &main_thread)
        .expect("subreaper must receive SIGCHLD from middle/leaf");
    assert_eq!(sub_chld.signo, SIGCHLD);
    while tasks
        .dequeue_deliverable_signal(&subreaper.owner, &main_thread)
        .is_some()
    {}

    // ---- Blocking wait4 interrupted cleanly by signal and by STW ----
    let long_child = tasks
        .fork_process(&subreaper.owner, ForkOptions::default(), &main_thread)
        .unwrap();

    // Signal interruption:
    let sub_task = subreaper.task;
    let sub_tg = subreaper.thread_group;
    let s_tasks = Arc::clone(&tasks);
    let s_domain = Arc::clone(&domain);
    let sig_sender = thread::spawn(move || {
        let reg = s_domain.register();
        while !s_tasks.waiters().is_in_interruptible_wait(sub_task) {
            thread::yield_now();
        }
        s_tasks
            .queue_group_signal(sub_tg, SIGUSR1, SigInfo::default(), &reg)
            .unwrap();
    });
    assert_eq!(
        tasks.wait_for_child(&subreaper.owner, -1, 0, &mut main_thread, &mut deferred),
        Err(WaitChildError::InterruptedBySignal)
    );
    sig_sender.join().unwrap();
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&subreaper.owner, &main_thread)
            .unwrap()
            .signo,
        SIGUSR1
    );

    // Stop-the-world interruption:
    let s_tasks2 = Arc::clone(&tasks);
    let stopper = thread::spawn(move || {
        while !s_tasks2.waiters().is_in_interruptible_wait(sub_task) {
            thread::yield_now();
        }
        s_tasks2.request_task_stop(sub_task);
    });
    assert_eq!(
        tasks.wait_for_child(&subreaper.owner, -1, 0, &mut main_thread, &mut deferred),
        Err(WaitChildError::InterruptedForStop)
    );
    stopper.join().unwrap();
    tasks.clear_task_stop(sub_task);

    // Clean teardown of all remaining processes.
    let _ = tasks.exit_task_with_status(long_child.owner, ExitStatus::Normal(0), &main_thread);
    let _ = tasks
        .wait_for_child(&subreaper.owner, -1, 0, &mut main_thread, &mut deferred)
        .unwrap();
    let _ = tasks.exit_task_with_status(subreaper.owner, ExitStatus::Normal(0), &main_thread);
    let _ = tasks
        .wait_for_child(&init.owner, -1, 0, &mut main_thread, &mut deferred)
        .unwrap();
    let _ = tasks.exit_task_with_status(init.owner, ExitStatus::Normal(0), &main_thread);
    assert!(
        tasks
            .reap_thread_group(init_tg, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
    assert_eq!(tasks.tasks_table().stats().live_rows, 0);
    assert_eq!(tasks.thread_groups_table().stats().live_rows, 0);
}

// ============================================================================
// 12. Audit Regressions: Medium #5-#9 (group exit drain without exit_group,
//     clone_thread/clone_process races, reap_thread_group guards,
//     notify_clone_reset with multiple WAIT_FLAG_EXCLUSIVE, request_stop_all)
// ============================================================================

#[test]
fn group_exit_status_is_the_wait_status_whatever_the_last_thread_exits_with() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mut deferred = DeferredList::new();
    let init = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let dumped = ExitStatus::Signaled {
        signo: SIGSEGV,
        core_dumped: true,
    };
    for (group, own, want) in [
        (
            group_exit_signaled(SIGKILL, false),
            ExitStatus::Normal(3),
            wstatus_signaled(SIGKILL, false),
        ),
        (
            group_exit_signaled(SIGSEGV, true),
            ExitStatus::Normal(3),
            wstatus_signaled(SIGSEGV, true),
        ),
        (5, ExitStatus::Normal(3), wstatus_exited(5)),
        (5, dumped, wstatus_exited(5)),
    ] {
        let child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        tasks.initiate_group_exit(child.thread_group, group);
        let exit = tasks.exit_task_with_status(child.owner, own, &thread);
        assert!(exit.was_last_in_group && exit.group_exited);
        assert_eq!(exit.wait_status, want, "group {group:#x}, own {own:?}");
        let reaped = tasks
            .wait_for_child(
                &init.owner,
                child.tgid as i32,
                0,
                &mut thread,
                &mut deferred,
            )
            .unwrap()
            .unwrap();
        assert_eq!((reaped.pid, reaped.wstatus), (child.tgid, want));
        tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    }
}

#[test]
fn regression_process_lifecycle_races_and_clone_reset_exclusive() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mut deferred = DeferredList::new();

    // Medium #5: `wait_for_group_threads_exit` wakes on normal sibling exit
    // WITHOUT `initiate_group_exit` (execve de-threading path)!
    let leader = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let tg = leader.thread_group;
    let s1 = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let s2 = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let leader_h = leader.task;

    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let exiter = thread::spawn(move || {
        let reg = t_domain.register();
        while !t_tasks.waiters().is_in_short_wait(leader_h) {
            thread::yield_now();
        }
        assert!(!t_tasks.exit_task(s1.owner, 0, &reg));
        assert!(!t_tasks.exit_task(s2.owner, 0, &reg));
    });
    assert_eq!(
        tasks
            .wait_for_group_threads_exit(&leader.owner, 1, &mut main_thread)
            .unwrap(),
        WaitResult::Woken
    );
    exiter.join().unwrap();
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(1));

    // Medium #7a: `reap_thread_group` MUST refuse reaping a live ThreadGroup!
    assert!(
        !tasks
            .reap_thread_group(tg, &main_thread, &mut deferred)
            .unwrap()
    );
    assert!(tasks.thread_groups_table().is_live(tg));

    // Medium #6a: `clone_thread` rejected once `initiate_group_exit` has started!
    let child = tasks
        .fork_process(&leader.owner, ForkOptions::default(), &main_thread)
        .unwrap();
    let child_tg = child.thread_group;
    tasks.initiate_group_exit(child_tg, 0);
    assert!(matches!(
        tasks.clone_thread(
            child_tg,
            SigSet::EMPTY,
            &main_thread,
            TaskHandleSet::default()
        ),
        Err(HostError::NotFound)
    ));

    // Medium #6b: `clone_process` on a ZOMBIE parent is rejected AND leaks ZERO SignalHandlers refs!
    let child_sh = tasks.thread_group_signal_handlers(child_tg).unwrap();
    assert_eq!(tasks.signal_handlers_refcount(child_sh), Some(1));
    let sh_live_before = tasks.signal_handlers_table().stats().live_rows;
    assert!(tasks.exit_task(child.owner, 0, &main_thread));
    assert_eq!(tasks.thread_group_is_zombie(child_tg), Some(true));

    assert!(matches!(
        tasks.clone_process(
            child_tg,
            true,
            SigSet::EMPTY,
            &main_thread,
            TaskHandleSet::default()
        ),
        Err(HostError::NotFound)
    ));
    assert_eq!(
        tasks.signal_handlers_refcount(child_sh),
        Some(1),
        "failed CLONE_SIGHAND on zombie parent must decrement SignalHandlers refcount back to 1"
    );
    assert!(matches!(
        tasks.clone_process(
            child_tg,
            false,
            SigSet::EMPTY,
            &main_thread,
            TaskHandleSet::default()
        ),
        Err(HostError::NotFound)
    ));
    assert_eq!(
        tasks.signal_handlers_table().stats().live_rows,
        sh_live_before,
        "failed fork on zombie parent must free newly allocated SignalHandlers row"
    );

    // Medium #7b: Double `reap_thread_group` returns `Ok(true)` once, then `Ok(false)`!
    assert!(
        tasks
            .reap_thread_group(child_tg, &main_thread, &mut deferred)
            .unwrap()
    );
    assert!(
        !tasks
            .reap_thread_group(child_tg, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
    assert!(!tasks.signal_handlers_table().is_live(child_sh));

    // Medium #8: `WaitTable::notify_clone_reset` wakes ALL 3 `WAIT_FLAG_EXCLUSIVE` waiters!
    let q = tasks.wait_table().create_queue(&main_thread).unwrap();
    let mut excl_tasks = Vec::new();
    let mut excl_joins = Vec::new();
    let woke_count = Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let sp = tasks
            .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .unwrap();
        let h = sp.task;
        excl_tasks.push(h);
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_woke = Arc::clone(&woke_count);
        excl_joins.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            let entry = t_tasks
                .wait_table()
                .attach(
                    q,
                    WakeKind::Task { task: h },
                    0x1,
                    WAIT_FLAG_EXCLUSIVE,
                    &reg,
                )
                .unwrap();
            let ticket = t_tasks.prepare_wait(h);
            let res = t_tasks.wait_with_ticket(
                &sp.owner,
                &mut reg,
                ticket,
                WaitKind::Interruptible,
                None,
            );
            assert_eq!(res, WaitResult::Woken);
            t_woke.fetch_add(1, Ordering::AcqRel);
            assert!(t_tasks.wait_table().detach(q, entry, &reg));
            let _ = t_tasks.exit_task(sp.owner, 0, &reg);
        }));
    }
    for &h in &excl_tasks {
        while !tasks.waiters().is_in_interruptible_wait(h) {
            thread::yield_now();
        }
    }
    assert_eq!(tasks.wait_table().queue_len(q), Some(3));

    let (_epoch, clone_res) = tasks
        .bump_sandbox_epoch_and_notify(&[q], 0x18, &main_thread, &mut deferred)
        .unwrap();
    assert_eq!(
        clone_res.task_wakes, 3,
        "notify_clone_reset must wake ALL 3 WAIT_FLAG_EXCLUSIVE waiters"
    );
    for j in excl_joins {
        j.join().unwrap();
    }
    assert_eq!(woke_count.load(Ordering::Acquire), 3);
    assert!(tasks.wait_table().destroy_queue(q, &main_thread));

    // Medium #9: `request_stop_all()` wakes a task parked in per-task `request_task_stop`
    // (`stw_cv` branch) so `wait_all_parked` succeeds promptly!
    let target = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let target_h = target.task;
    let entered_park = Arc::new(AtomicBool::new(false));
    let target_join = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_entered = Arc::clone(&entered_park);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = target.owner;
            while !t_tasks.is_task_stop_requested(target_h) {
                thread::yield_now();
            }
            t_entered.store(true, Ordering::Release);
            let (o, did_park) = t_tasks.park_if_stop_requested(owner, &mut reg);
            owner = o;
            assert!(did_park);
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };
    tasks.request_task_stop(target_h);
    while !entered_park.load(Ordering::Acquire) || !tasks.waiters().is_parked_for_stop(target_h) {
        thread::yield_now();
    }
    // Give target a moment to enter the per-task `stw_cv.wait` branch.
    thread::sleep(Duration::from_millis(5));
    // Now broadcast `request_stop_all` -> must wake target out of `stw_cv` into `thread.park_with`!
    tasks.request_stop_all();
    assert!(
        tasks.wait_all_parked(Some(&main_thread), Duration::from_secs(2)),
        "request_stop_all must wake per-task stw_cv sleepers so wait_all_parked succeeds"
    );
    tasks.clear_task_stop(target_h);
    tasks.unpark_all();
    target_join.join().unwrap();

    // Final cleanup.
    assert!(tasks.exit_task(leader.owner, 0, &main_thread));
    assert!(
        tasks
            .reap_thread_group(tg, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
    assert_eq!(tasks.tasks_table().stats().live_rows, 0);
    assert_eq!(tasks.thread_groups_table().stats().live_rows, 0);
    assert_eq!(tasks.signal_handlers_table().stats().live_rows, 0);
}
