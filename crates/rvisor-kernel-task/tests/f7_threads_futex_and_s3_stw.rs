#![forbid(unsafe_code)]

//! Comprehensive tests for:
//! - Package F7: multi-thread groups (`clone_thread_with_options`, `tkill`,
//!   `tgkill`, group exit), sharded futex table (`FUTEX_WAIT`/`WAKE`/`BITSET`/
//!   `REQUEUE`/`CMP_REQUEUE`, `WouldFault` lock drop, shared keys), and
//!   robust futex list cleanup (`FUTEX_OWNER_DIED`).
//! - Package F10 (task half): `fork_process`, zombie lifecycle, `wait4`/`waitpid`
//!   (`pid > 0`, `-1`, `0`, `< -1`, `WNOHANG`, `WUNTRACED`, `WCONTINUED`,
//!   `WNOWAIT`, `ECHILD`, signal/stop interrupt), `SIGCHLD`, reparenting to
//!   `init` and `PR_SET_CHILD_SUBREAPER`.
//! - Package S3: `StopTheWorldCoordinator` 8-thread 20-cycle stress test,
//!   stuck `WaitKind::Short` timeout rollback rule, `WorldStoppedGuard` drop
//!   safety net, plus S5a `ClockRebase` and S5b `sandbox_epoch` helpers.

mod common;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_SIGINFO, SIGCHLD, SIGKILL, SIGSEGV, SIGSTOP, SIGUSR1, SIGUSR2, SigInfo,
    SigSet, SignalStack,
};
use rvisor_kernel_core::kind::{AddressSpace, Credentials, FdTable, FsContext, Namespace};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    DeferredList, Handle, OwnershipState, QuiescenceDomain, held_lock_count, is_holding_lock_level,
};
use rvisor_kernel_task::{
    CLD_EXITED, ClockId, ClockOffsets, ClockRebase, DeferredAction, ExitStatus,
    FUTEX_BITSET_MATCH_ANY, FUTEX_OP_ADD, FUTEX_OP_ANDN, FUTEX_OP_CMP_EQ, FUTEX_OP_CMP_GE,
    FUTEX_OP_CMP_GT, FUTEX_OP_CMP_LE, FUTEX_OP_CMP_LT, FUTEX_OP_CMP_NE, FUTEX_OP_OPARG_SHIFT,
    FUTEX_OP_OR, FUTEX_OP_SET, FUTEX_OP_XOR, FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS,
    ForkOptions, FutexError, FutexKey, FutexMemError, GuestFutexMemory, ROBUST_LIST_HEAD_SIZE,
    RestartKind, RobustListState, SleepResult, SnapshotClocks, StopTheWorldCoordinator,
    StopWorldError, TASK_FLAG_STOP_REQUESTED, TaskHandleSet, TaskTables, ThreadCloneOptions,
    WAIT_FLAG_EXCLUSIVE, WCONTINUED, WNOHANG, WNOWAIT, WUNTRACED, WaitChildError, WaitChildResult,
    WaitKind, WaitResult, WakeKind, apply_signed_offset, futex_wake_op_val3, group_exit_signaled,
    wcoredump, wexitstatus, wifcontinued, wifexited, wifsignaled, wifstopped, wstatus_exited,
    wstatus_signaled, wstopsig, wtermsig,
};

// ============================================================================
// Mock Non-Faulting Guest Futex Memory (100% safe Rust)
// ============================================================================

struct MockFutexMem {
    words: Mutex<HashMap<u64, Arc<AtomicU32>>>,
    /// Optional page-level residency gate (page_addr -> resident).
    non_resident_pages: Mutex<HashMap<u64, bool>>,
    /// If true, asserts `LockLevel::FutexBucket` is held during `load_u32_nonfaulting`.
    assert_bucket_lock_held: AtomicBool,
    would_fault_count: AtomicUsize,
}

impl MockFutexMem {
    fn new() -> Self {
        Self {
            words: Mutex::new(HashMap::new()),
            non_resident_pages: Mutex::new(HashMap::new()),
            assert_bucket_lock_held: AtomicBool::new(false),
            would_fault_count: AtomicUsize::new(0),
        }
    }

    fn write_u32(&self, uaddr: u64, val: u32) {
        assert_eq!(uaddr & 3, 0);
        let cell = self.cell_for(uaddr);
        cell.store(val, Ordering::SeqCst);
    }

    fn read_u32(&self, uaddr: u64) -> u32 {
        assert_eq!(uaddr & 3, 0);
        self.cell_for(uaddr).load(Ordering::SeqCst)
    }

    fn write_u64(&self, uaddr: u64, val: u64) {
        assert_eq!(uaddr & 7, 0);
        self.write_u32(uaddr, val as u32);
        self.write_u32(uaddr + 4, (val >> 32) as u32);
    }

    fn set_page_resident(&self, addr: u64, resident: bool) {
        let page = addr & !0xfff;
        self.non_resident_pages
            .lock()
            .unwrap()
            .insert(page, resident);
    }

    fn is_page_resident(&self, addr: u64) -> bool {
        let page = addr & !0xfff;
        self.non_resident_pages
            .lock()
            .unwrap()
            .get(&page)
            .copied()
            .unwrap_or(true)
    }

    fn cell_for(&self, uaddr: u64) -> Arc<AtomicU32> {
        let mut map = self.words.lock().unwrap();
        Arc::clone(
            map.entry(uaddr)
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        )
    }
}

impl GuestFutexMemory for MockFutexMem {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if (uaddr & 3) != 0 {
            return Err(FutexMemError::Unaligned);
        }
        if self.assert_bucket_lock_held.load(Ordering::Acquire) {
            assert!(
                is_holding_lock_level(LockLevel::FutexBucket),
                "load_u32_nonfaulting expected LockLevel::FutexBucket held"
            );
        }
        if !self.is_page_resident(uaddr) {
            self.would_fault_count.fetch_add(1, Ordering::AcqRel);
            return Err(FutexMemError::WouldFault);
        }
        Ok(self.cell_for(uaddr).load(Ordering::Acquire))
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        uaddr: u64,
        expected: u32,
        desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        if (uaddr & 3) != 0 {
            return Err(FutexMemError::Unaligned);
        }
        if !self.is_page_resident(uaddr) {
            self.would_fault_count.fetch_add(1, Ordering::AcqRel);
            return Err(FutexMemError::WouldFault);
        }
        let cell = self.cell_for(uaddr);
        Ok(cell.compare_exchange(expected, desired, Ordering::AcqRel, Ordering::Acquire))
    }
}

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
// 3. Package F7: Futex Wait/Wake/Bitset/Timeout/Signal & Shared Key
// ============================================================================

#[test]
fn f7_futex_wait_wake_bitset_timeout_signal_and_shared_key() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());

    let as1 = Handle::<AddressSpace>::from_raw_parts(10, 1);
    let as2 = Handle::<AddressSpace>::from_raw_parts(20, 1);

    let mut p0 = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space: as1,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let uaddr = 0x4000_1000u64;
    let key = FutexKey::Private {
        address_space: as1,
        uaddr,
    };

    // Validation checks: unaligned uaddr & zero bitset -> EINVAL.
    assert_eq!(
        tasks.futex_table().futex_wait(
            &tasks,
            &mut p0.owner,
            FutexKey::Private {
                address_space: as1,
                uaddr: uaddr + 2,
            },
            0,
            None,
            mem.as_ref(),
            &mut main_thread,
        ),
        Err(FutexError::Errno(Errno::EINVAL))
    );
    assert_eq!(
        tasks.futex_table().futex_wait_bitset(
            &tasks,
            &mut p0.owner,
            key,
            0,
            0,
            None,
            mem.as_ref(),
            &mut main_thread,
        ),
        Err(FutexError::Errno(Errno::EINVAL))
    );
    assert_eq!(
        tasks.futex_table().futex_wake_bitset(&tasks, key, 1, 0),
        Err(FutexError::Errno(Errno::EINVAL))
    );

    // Mismatch (`*uaddr != expected`) -> EAGAIN immediately.
    mem.write_u32(uaddr, 42);
    assert_eq!(
        tasks.futex_table().futex_wait(
            &tasks,
            &mut p0.owner,
            key,
            41,
            None,
            mem.as_ref(),
            &mut main_thread,
        ),
        Err(FutexError::Errno(Errno::EAGAIN))
    );

    // Timeout -> ETIMEDOUT after deadline.
    let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 20_000_000); // 20 ms
    let t0 = Instant::now();
    assert_eq!(
        tasks.futex_table().futex_wait(
            &tasks,
            &mut p0.owner,
            key,
            42,
            Some(dl),
            mem.as_ref(),
            &mut main_thread,
        ),
        Err(FutexError::Errno(Errno::ETIMEDOUT))
    );
    assert!(t0.elapsed() >= Duration::from_millis(18));
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);

    // Signal interrupt -> EINTR, keeping deadline in RestartRecord.
    let dl_long = ClockRebase::new().deadline_after(ClockId::Monotonic, 5_000_000_000);
    let p0_task = p0.task;
    let p0_tg = p0.thread_group;
    let s_tasks = Arc::clone(&tasks);
    let s_domain = Arc::clone(&domain);
    let sender = thread::spawn(move || {
        let reg = s_domain.register();
        while !s_tasks.waiters().is_in_interruptible_wait(p0_task) {
            thread::yield_now();
        }
        s_tasks
            .queue_group_signal(p0_tg, SIGUSR1, SigInfo::default(), &reg)
            .unwrap();
    });
    assert_eq!(
        tasks.futex_table().futex_wait(
            &tasks,
            &mut p0.owner,
            key,
            42,
            Some(dl_long),
            mem.as_ref(),
            &mut main_thread,
        ),
        Err(FutexError::Errno(Errno::EINTR))
    );
    sender.join().unwrap();
    assert_eq!(tasks.restart_record(&p0.owner).deadline(), Some(dl_long));
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&p0.owner, &main_thread)
            .unwrap()
            .signo,
        SIGUSR1
    );
    tasks.restart_record_mut(&mut p0.owner).clear();

    // FUTEX_WAIT_BITSET / FUTEX_WAKE_BITSET selective wake across 3 threads.
    let bitsets = [0x01u32, 0x02u32, 0x04u32];
    let woke_flags: Vec<Arc<AtomicBool>> =
        (0..3).map(|_| Arc::new(AtomicBool::new(false))).collect();
    let mut joins = Vec::new();
    let mut waiter_tasks = Vec::new();
    for i in 0..3 {
        let mut child = tasks
            .clone_thread(p0_tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .unwrap();
        waiter_tasks.push(child.task);
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_flag = Arc::clone(&woke_flags[i]);
        let bs = bitsets[i];
        joins.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            let res = t_tasks.futex_table().futex_wait_bitset(
                &t_tasks,
                &mut child.owner,
                key,
                42,
                bs,
                None,
                t_mem.as_ref(),
                &mut reg,
            );
            assert_eq!(res, Ok(()));
            t_flag.store(true, Ordering::Release);
            let _ = t_tasks.exit_task(child.owner, 0, &reg);
        }));
    }

    for &wt in &waiter_tasks {
        while !tasks.waiters().is_in_interruptible_wait(wt) {
            thread::yield_now();
        }
    }
    assert_eq!(tasks.futex_table().live_waiter_count(), 3);

    // Non-intersecting bitset 0x8 wakes 0.
    assert_eq!(
        tasks.futex_table().futex_wake_bitset(&tasks, key, 10, 0x08),
        Ok(0)
    );
    // Bitset 0x02 wakes ONLY thread 1.
    assert_eq!(
        tasks.futex_table().futex_wake_bitset(&tasks, key, 10, 0x02),
        Ok(1)
    );
    joins.remove(1).join().unwrap();
    assert!(woke_flags[1].load(Ordering::Acquire));
    assert!(!woke_flags[0].load(Ordering::Acquire));
    assert!(!woke_flags[2].load(Ordering::Acquire));

    // Bitset 0x05 wakes threads 0 and 2.
    assert_eq!(
        tasks.futex_table().futex_wake_bitset(&tasks, key, 10, 0x05),
        Ok(2)
    );
    for j in joins {
        j.join().unwrap();
    }
    assert!(woke_flags[0].load(Ordering::Acquire));
    assert!(woke_flags[2].load(Ordering::Acquire));
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);

    // FutexKey::Shared across two processes with different guest virtual addresses!
    let shared_key = FutexKey::Shared {
        backing_id: 0x5555,
        offset: 0x100,
    };
    let uaddr_in_p1 = 0x7000_0100u64;
    mem.write_u32(uaddr_in_p1, 9);
    let mut p1 = tasks
        .clone_process(
            p0_tg,
            false,
            SigSet::EMPTY,
            &main_thread,
            TaskHandleSet {
                address_space: as2,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let p1_task = p1.task;
    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let t_mem = Arc::clone(&mem);
    let j_shared = thread::spawn(move || {
        let mut reg = t_domain.register();
        let res = t_tasks.futex_table().futex_wait_bitset_at(
            &t_tasks,
            &mut p1.owner,
            shared_key,
            uaddr_in_p1,
            9,
            FUTEX_BITSET_MATCH_ANY,
            None,
            t_mem.as_ref(),
            &mut reg,
        );
        assert_eq!(res, Ok(()));
        let _ = t_tasks.exit_task(p1.owner, 0, &reg);
    });
    while !tasks.waiters().is_in_interruptible_wait(p1_task) {
        thread::yield_now();
    }
    assert_eq!(tasks.futex_table().futex_wake(&tasks, shared_key, 1), Ok(1));
    j_shared.join().unwrap();
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);

    let _ = tasks.exit_task(p0.owner, 0, &main_thread);
}

// ============================================================================
// 4. Package F7: `WouldFault` Drops `FutexBucket` Lock Cleanly & Retries
// ============================================================================

#[test]
fn f7_futex_would_fault_drops_bucket_lock_and_retries() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mem = MockFutexMem::new();
    mem.assert_bucket_lock_held.store(true, Ordering::Release);

    let as_h = Handle::<AddressSpace>::from_raw_parts(7, 1);
    let mut p = tasks
        .spawn_init_process(
            &thread,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();

    let uaddr = 0x5000_2000u64;
    let key1 = FutexKey::Private {
        address_space: as_h,
        uaddr,
    };
    let key2 = FutexKey::Private {
        address_space: as_h,
        uaddr: uaddr + 0x1000,
    };
    mem.write_u32(uaddr, 123);
    mem.set_page_resident(uaddr, false);

    // 1. futex_wait returns WouldFault(uaddr) with ZERO locks held!
    let res =
        tasks
            .futex_table()
            .futex_wait(&tasks, &mut p.owner, key1, 123, None, &mem, &mut thread);
    assert_eq!(res, Err(FutexError::WouldFault(uaddr)));
    assert_eq!(
        held_lock_count(),
        0,
        "FutexBucket lock MUST be dropped before returning WouldFault"
    );
    assert!(!is_holding_lock_level(LockLevel::FutexBucket));
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);

    // 2. futex_cmp_requeue (cross-bucket or same-bucket) also drops ALL bucket locks on WouldFault!
    let rq_res = tasks
        .futex_table()
        .futex_cmp_requeue(&tasks, key1, key2, 1, 1, 123, &mem);
    assert_eq!(rq_res, Err(FutexError::WouldFault(uaddr)));
    assert_eq!(
        held_lock_count(),
        0,
        "both FutexBucket locks MUST be dropped before returning WouldFault"
    );

    // 3. Simulate faulting page in outside ALL locks, then retry!
    assert_eq!(held_lock_count(), 0);
    mem.set_page_resident(uaddr, true);
    mem.write_u32(uaddr, 999);
    // Retry futex_wait with expected=123 -> now sees resident 999 -> EAGAIN cleanly!
    assert_eq!(
        tasks
            .futex_table()
            .futex_wait(&tasks, &mut p.owner, key1, 123, None, &mem, &mut thread,),
        Err(FutexError::Errno(Errno::EAGAIN))
    );
    // Retry futex_cmp_requeue with expected=999 -> succeeds with 0!
    assert_eq!(
        tasks
            .futex_table()
            .futex_cmp_requeue(&tasks, key1, key2, 1, 1, 999, &mem),
        Ok(0)
    );
    assert_eq!(held_lock_count(), 0);
    assert_eq!(mem.would_fault_count.load(Ordering::Acquire), 2);

    let _ = tasks.exit_task(p.owner, 0, &thread);
}

// ============================================================================
// 5. Package F7: `FUTEX_CMP_REQUEUE` Same-Bucket & Cross-Bucket Contention
// ============================================================================

#[test]
fn f7_futex_cmp_requeue_same_and_cross_bucket_high_contention() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());

    let as_h = Handle::<AddressSpace>::from_raw_parts(33, 1);
    let leader = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = leader.thread_group;

    // Find a same-bucket pair and a distinct-bucket pair dynamically.
    let base_addr = 0x6000_0000u64;
    let key_a = FutexKey::Private {
        address_space: as_h,
        uaddr: base_addr,
    };
    let bucket_a = tasks.futex_table().bucket_index(key_a);

    let mut same_bucket_key = None;
    let mut diff_bucket_key = None;
    for step in 1u64..4096 {
        let candidate = FutexKey::Private {
            address_space: as_h,
            uaddr: base_addr + step * 4,
        };
        let b = tasks.futex_table().bucket_index(candidate);
        if b == bucket_a && same_bucket_key.is_none() {
            same_bucket_key = Some(candidate);
        } else if b != bucket_a && diff_bucket_key.is_none() {
            diff_bucket_key = Some(candidate);
        }
        if same_bucket_key.is_some() && diff_bucket_key.is_some() {
            break;
        }
    }
    let key_same = same_bucket_key.expect("must find a same-bucket collision key");
    let key_diff = diff_bucket_key.expect("must find a different-bucket key");
    assert_eq!(tasks.futex_table().bucket_index(key_same), bucket_a);
    assert_ne!(tasks.futex_table().bucket_index(key_diff), bucket_a);

    // Deterministic verification for BOTH same-bucket AND cross-bucket (in both directions!).
    for &(src, dst) in &[(key_a, key_same), (key_a, key_diff), (key_diff, key_a)] {
        mem.write_u32(src.addr(), 55);
        mem.write_u32(dst.addr(), 77);

        let mut joins = Vec::new();
        let mut waiter_handles = Vec::new();
        for _ in 0..6 {
            let mut w = tasks
                .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
                .unwrap();
            waiter_handles.push(w.task);
            let t_tasks = Arc::clone(&tasks);
            let t_domain = Arc::clone(&domain);
            let t_mem = Arc::clone(&mem);
            joins.push(thread::spawn(move || {
                let mut reg = t_domain.register();
                let res = t_tasks.futex_table().futex_wait(
                    &t_tasks,
                    &mut w.owner,
                    src,
                    55,
                    None,
                    t_mem.as_ref(),
                    &mut reg,
                );
                assert_eq!(res, Ok(()));
                let _ = t_tasks.exit_task(w.owner, 0, &reg);
            }));
        }
        for &wh in &waiter_handles {
            while !tasks.waiters().is_in_interruptible_wait(wh) {
                thread::yield_now();
            }
        }

        // Value mismatch -> EAGAIN, zero waiters touched!
        assert_eq!(
            tasks
                .futex_table()
                .futex_cmp_requeue(&tasks, src, dst, 2, 3, 999, mem.as_ref()),
            Err(FutexError::Errno(Errno::EAGAIN))
        );
        assert_eq!(tasks.futex_table().live_waiter_count(), 6);

        // Wake 2 from src, requeue 3 from src -> dst, leave 1 on src; total = 5!
        assert_eq!(
            tasks
                .futex_table()
                .futex_cmp_requeue(&tasks, src, dst, 2, 3, 55, mem.as_ref()),
            Ok(5)
        );
        // Waking dst wakes the 3 requeued waiters; waking src wakes the 1 remaining waiter!
        assert_eq!(tasks.futex_table().futex_wake(&tasks, dst, 10), Ok(3));
        assert_eq!(tasks.futex_table().futex_wake(&tasks, src, 10), Ok(1));

        for j in joins {
            j.join().unwrap();
        }
        assert_eq!(tasks.futex_table().live_waiter_count(), 0);
    }

    // High multi-threaded contention: 8 threads hammering bidirectional cross-bucket
    // and same-bucket FUTEX_CMP_REQUEUE + FUTEX_WAIT + FUTEX_WAKE -> zero deadlocks!
    mem.write_u32(key_a.addr(), 1);
    mem.write_u32(key_diff.addr(), 1);
    mem.write_u32(key_same.addr(), 1);

    let barrier = Arc::new(Barrier::new(8));
    let done = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(AtomicUsize::new(0));
    let mut stress_joins = Vec::new();

    for idx in 0..8usize {
        let mut w = tasks
            .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .unwrap();
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_bar = Arc::clone(&barrier);
        let t_done = Arc::clone(&done);
        let t_ops = Arc::clone(&ops);

        stress_joins.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            t_bar.wait();
            if idx < 4 {
                // 4 waiter threads cycling short timed futex_waits on A, diff, and same.
                let keys = [key_a, key_diff, key_same];
                let mut i = 0usize;
                while !t_done.load(Ordering::Acquire) {
                    let k = keys[(idx + i) % keys.len()];
                    let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000); // 2 ms
                    let _ = t_tasks.futex_table().futex_wait(
                        &t_tasks,
                        &mut w.owner,
                        k,
                        1,
                        Some(dl),
                        t_mem.as_ref(),
                        &mut reg,
                    );
                    i += 1;
                    t_ops.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                // 4 requeuer threads hammering opposite directions simultaneously!
                let pairs = match idx {
                    4 => [(key_a, key_diff), (key_diff, key_a)],
                    5 => [(key_diff, key_a), (key_a, key_diff)],
                    6 => [(key_a, key_same), (key_same, key_a)],
                    _ => [(key_same, key_diff), (key_diff, key_same)],
                };
                for iter in 0..300usize {
                    let (src, dst) = pairs[iter & 1];
                    let _ = t_tasks.futex_table().futex_cmp_requeue(
                        &t_tasks,
                        src,
                        dst,
                        1,
                        2,
                        1,
                        t_mem.as_ref(),
                    );
                    let _ = t_tasks.futex_table().futex_wake(&t_tasks, dst, 2);
                    t_ops.fetch_add(1, Ordering::Relaxed);
                }
            }
            let _ = t_tasks.exit_task(w.owner, 0, &reg);
        }));
    }

    // Wait for the 4 requeuer threads to finish, then stop the 4 waiters.
    for j in stress_joins.drain(4..) {
        j.join().unwrap();
    }
    done.store(true, Ordering::Release);
    let _ = tasks.futex_table().futex_wake(&tasks, key_a, 16);
    let _ = tasks.futex_table().futex_wake(&tasks, key_diff, 16);
    let _ = tasks.futex_table().futex_wake(&tasks, key_same, 16);
    for j in stress_joins {
        j.join().unwrap();
    }

    assert!(ops.load(Ordering::Acquire) >= 1200);
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);
    let _ = tasks.exit_task(leader.owner, 0, &main_thread);
}

// ============================================================================
// 6. Package F7: Robust Futex List Exit Cleanup (`FUTEX_OWNER_DIED` + Wake)
// ============================================================================

#[test]
fn f7_robust_list_exit_sets_owner_died_and_wakes_waiter() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());

    let as_h = Handle::<AddressSpace>::from_raw_parts(44, 1);
    let mut owner_task = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = owner_task.thread_group;
    let dying_tid = owner_task.tid;

    // Validate set_robust_list length check (24 bytes required on 64-bit Linux).
    assert_eq!(
        tasks.set_robust_list(&mut owner_task.owner, 0x8000_0000, 16),
        Err(Errno::EINVAL)
    );
    assert_eq!(RobustListState::new(0x8000_0000, 32), Err(Errno::EINVAL));

    // Layout in mock guest memory:
    // - robust_list_head at 0x8000_0000 (24 bytes):
    //     +0: list.next = entry1 (0x8000_0100)
    //     +8: futex_offset = -8i64 (futex u32 sits 8 bytes BEFORE list node!)
    //     +16: list_op_pending = entry_pending (0x8000_0300)
    // - entry1 (0x8000_0100): next = entry2 (0x8000_0200); futex at 0x8000_00F8 = dying_tid | FUTEX_WAITERS
    // - entry2 (0x8000_0200): next = head   (0x8000_0000); futex at 0x8000_01F8 = other_tid (NOT dying_tid!)
    // - entry_pending (0x8000_0300): futex at 0x8000_02F8 = dying_tid | FUTEX_WAITERS
    let head = 0x8000_0000u64;
    let entry1 = 0x8000_0100u64;
    let entry2 = 0x8000_0200u64;
    let entry_pending = 0x8000_0300u64;
    let futex_offset: i64 = -8;

    let futex1_uaddr = entry1.wrapping_add(futex_offset as u64);
    let futex2_uaddr = entry2.wrapping_add(futex_offset as u64);
    let futex_pending_uaddr = entry_pending.wrapping_add(futex_offset as u64);
    let other_tid = dying_tid + 500;

    mem.write_u64(head, entry1);
    mem.write_u64(head + 8, futex_offset as u64);
    mem.write_u64(head + 16, entry_pending);
    mem.write_u64(entry1, entry2);
    mem.write_u64(entry2, head);
    mem.write_u64(entry_pending, head);

    let init_word1 = dying_tid | FUTEX_WAITERS;
    let init_word2 = other_tid;
    let init_word_p = dying_tid | FUTEX_WAITERS;
    mem.write_u32(futex1_uaddr, init_word1);
    mem.write_u32(futex2_uaddr, init_word2);
    mem.write_u32(futex_pending_uaddr, init_word_p);

    tasks
        .set_robust_list(&mut owner_task.owner, head, ROBUST_LIST_HEAD_SIZE)
        .unwrap();
    assert_eq!(
        tasks.get_robust_list(&owner_task.owner),
        (head, ROBUST_LIST_HEAD_SIZE)
    );

    // Park two waiter threads on futex1 and futex_pending!
    let key1 = FutexKey::Private {
        address_space: as_h,
        uaddr: futex1_uaddr,
    };
    let key_p = FutexKey::Private {
        address_space: as_h,
        uaddr: futex_pending_uaddr,
    };

    let mut w1 = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let mut w2 = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let w1_h = w1.task;
    let w2_h = w2.task;

    let j1 = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            assert_eq!(
                t_tasks.futex_table().futex_wait(
                    &t_tasks,
                    &mut w1.owner,
                    key1,
                    init_word1,
                    None,
                    t_mem.as_ref(),
                    &mut reg,
                ),
                Ok(())
            );
            let _ = t_tasks.exit_task(w1.owner, 0, &reg);
        })
    };
    let j2 = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            assert_eq!(
                t_tasks.futex_table().futex_wait(
                    &t_tasks,
                    &mut w2.owner,
                    key_p,
                    init_word_p,
                    None,
                    t_mem.as_ref(),
                    &mut reg,
                ),
                Ok(())
            );
            let _ = t_tasks.exit_task(w2.owner, 0, &reg);
        })
    };

    while !tasks.waiters().is_in_interruptible_wait(w1_h)
        || !tasks.waiters().is_in_interruptible_wait(w2_h)
    {
        thread::yield_now();
    }

    // Mark entry1's page non-resident to ALSO prove robust-list fault_in runs with 0 locks held!
    mem.set_page_resident(futex1_uaddr, false);
    let fault_in_calls = AtomicUsize::new(0);

    let (r_head, r_len) = tasks.get_robust_list(&owner_task.owner);
    let robust = RobustListState::new(r_head, r_len).unwrap();
    let report = tasks.futex_table().exit_robust_list_with_hooks(
        &tasks,
        dying_tid,
        robust,
        mem.as_ref(),
        |uaddr| {
            Ok(FutexKey::Private {
                address_space: as_h,
                uaddr,
            })
        },
        |fault_addr| {
            assert_eq!(
                held_lock_count(),
                0,
                "fault_in during exit_robust_list MUST be called with 0 kernel locks held"
            );
            fault_in_calls.fetch_add(1, Ordering::AcqRel);
            mem.set_page_resident(fault_addr, true);
            Ok(())
        },
    );

    j1.join().unwrap();
    j2.join().unwrap();

    assert!(fault_in_calls.load(Ordering::Acquire) >= 1);
    assert_eq!(report.entries_walked, 3);
    assert_eq!(report.futexes_marked_died, 2);
    assert_eq!(report.waiters_woken, 2);

    // Verify FUTEX_OWNER_DIED set & TID cleared on entry1 and pending, untouched on entry2!
    let w1_after = mem.read_u32(futex1_uaddr);
    assert_eq!(w1_after & FUTEX_OWNER_DIED, FUTEX_OWNER_DIED);
    assert_eq!(w1_after & FUTEX_TID_MASK, 0);
    assert_eq!(w1_after & FUTEX_WAITERS, FUTEX_WAITERS);

    assert_eq!(mem.read_u32(futex2_uaddr), other_tid);

    let wp_after = mem.read_u32(futex_pending_uaddr);
    assert_eq!(wp_after & FUTEX_OWNER_DIED, FUTEX_OWNER_DIED);
    assert_eq!(wp_after & FUTEX_TID_MASK, 0);

    assert_eq!(tasks.futex_table().live_waiter_count(), 0);
    let _ = tasks.exit_task(owner_task.owner, 0, &main_thread);
}

// ============================================================================
// 7. Package S3: Stop-The-World 8-Thread 20-Cycle Stress Test
// ============================================================================

#[test]
fn stw_membership_exec_before_service_parks() {
    common::test_host();
    let domain = QuiescenceDomain::new();
    let coord = domain.register();
    let tasks = TaskTables::new(domain.clone()).unwrap();
    let parent = tasks
        .spawn_init_process(&coord, TaskHandleSet::default())
        .unwrap();
    let stw = StopTheWorldCoordinator::new();
    let timeout = Duration::from_secs(3);
    let ready = Barrier::new(2);

    thread::scope(|s| {
        let service = s.spawn(|| {
            let mut reg = domain.register();
            ready.wait();
            let deadline = Instant::now() + timeout;
            while !reg.is_park_requested() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let child = tasks
                .spawn_exec_process(&reg, TaskHandleSet::default())
                .unwrap();
            assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
        });
        let (kick, kicked) = std::sync::mpsc::channel();
        let parent_domain = &domain;
        let parent_tasks = &tasks;
        let parent_worker = s.spawn(move || {
            let mut reg = parent_domain.register();
            kicked.recv_timeout(timeout).unwrap();
            assert!(
                parent_tasks
                    .park_if_stop_requested(parent.owner, &mut reg)
                    .1
            );
        });
        ready.wait();
        let guard = stw
            .stop_the_world_with_caller(&tasks, &domain, Some(&coord), timeout, |_| {
                let _ = kick.send(());
            })
            .unwrap();
        let alive = tasks.alive_tasks();
        assert_eq!(alive.len(), 2);
        for task in alive {
            assert!(
                tasks.is_task_stop_requested(task),
                "alive task {task:?} has no stop request"
            );
            assert!(tasks.waiters().is_parked_for_stop(task));
            assert_eq!(tasks.ownership_state(task), Some(OwnershipState::Parked));
            assert!(guard.parked_tasks().contains(&task));
        }
        assert!(!parent_worker.is_finished());
        assert!(!service.is_finished());
        guard.resume();
    });
    for task in tasks.alive_tasks() {
        assert!(!tasks.is_task_stop_requested(task));
        assert!(!tasks.waiters().is_parked_for_stop(task));
    }
}

#[test]
fn s3_stw_8_threads_20_cycles_mixed_workloads() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());
    let stw = Arc::new(StopTheWorldCoordinator::new());

    let as_h = Handle::<AddressSpace>::from_raw_parts(99, 1);
    let futex_uaddr = 0x7000_4000u64;
    let futex_key = FutexKey::Private {
        address_space: as_h,
        uaddr: futex_uaddr,
    };
    mem.write_u32(futex_uaddr, 1);

    // Spawn 8 guest tasks in one process.
    let leader = tasks
        .spawn_init_process(
            &coord_reg,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = leader.thread_group;
    let mut spawned = vec![leader];
    for _ in 1..8 {
        spawned.push(
            tasks
                .clone_thread(
                    tg,
                    SigSet::EMPTY,
                    &coord_reg,
                    TaskHandleSet {
                        address_space: as_h,
                        ..TaskHandleSet::default()
                    },
                )
                .unwrap(),
        );
    }

    // Per-task simulated vCPU kick flag map.
    let kick_flags: Arc<HashMap<u64, Arc<AtomicBool>>> = Arc::new(
        spawned
            .iter()
            .map(|s| (s.task.to_u64(), Arc::new(AtomicBool::new(false))))
            .collect(),
    );
    let kick_count = Arc::new(AtomicUsize::new(0));
    let stop_test = Arc::new(AtomicBool::new(false));
    let work_counter = Arc::new(AtomicU64::new(0));
    let world_stopped_flag = Arc::new(AtomicBool::new(false));
    let ready_barrier = Arc::new(Barrier::new(9));

    let short_task_handles = [spawned[6].task, spawned[7].task];
    let mut workers = Vec::new();

    for (idx, sp) in spawned.into_iter().enumerate() {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_stop = Arc::clone(&stop_test);
        let t_work = Arc::clone(&work_counter);
        let t_world_stopped = Arc::clone(&world_stopped_flag);
        let t_ready = Arc::clone(&ready_barrier);
        let my_kick = Arc::clone(&kick_flags[&sp.task.to_u64()]);

        workers.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = sp.owner;
            let task = sp.task;
            let mut my_iters = 0u64;
            t_tasks.general_regs_mut(&mut owner).x[1] = idx as u64;

            t_ready.wait();

            while !t_stop.load(Ordering::Acquire) {
                // Invariant: NO worker may run work while WorldStoppedGuard is active!
                assert!(
                    !t_world_stopped.load(Ordering::Acquire),
                    "worker {idx} executed while WorldStoppedGuard was held!"
                );

                match idx {
                    0 | 1 => {
                        // Workload A: Running vCPU (offline for quiescence), exits when kicked!
                        my_kick.store(false, Ordering::Release);
                        reg.while_offline(|| {
                            let start = Instant::now();
                            while !my_kick.load(Ordering::Acquire)
                                && !t_stop.load(Ordering::Acquire)
                                && start.elapsed() < Duration::from_millis(2)
                            {
                                core::hint::spin_loop();
                            }
                        });
                        if !t_world_stopped.load(Ordering::Acquire) {
                            t_work.fetch_add(1, Ordering::Relaxed);
                            my_iters += 1;
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                    }
                    2 | 3 => {
                        // Workload B: Interruptible wait (sleep / readiness wait).
                        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 15_000_000);
                        let res = t_tasks.sleep_interruptible(&mut owner, &mut reg, dl, 101);
                        if matches!(res, SleepResult::InterruptedByStop { .. }) {
                            assert!(t_tasks.restart_record(&owner).deadline().is_some());
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                    }
                    4 | 5 => {
                        // Workload C: Blocked in futex_wait with armed deadline, restarting cleanly.
                        let dl = t_tasks
                            .restart_record(&owner)
                            .deadline()
                            .unwrap_or_else(|| {
                                ClockRebase::new().deadline_after(ClockId::Monotonic, 20_000_000)
                            });
                        let res = t_tasks.futex_table().futex_wait(
                            &t_tasks,
                            &mut owner,
                            futex_key,
                            1,
                            Some(dl),
                            t_mem.as_ref(),
                            &mut reg,
                        );
                        if res == Err(FutexError::InterruptedForStop) {
                            assert_eq!(
                                t_tasks.restart_record(&owner).kind(),
                                RestartKind::StopTheWorld
                            );
                            assert_eq!(t_tasks.restart_record(&owner).deadline(), Some(dl));
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                    }
                    _ => {
                        // Workload D: Brief WaitKind::Short (simulated pager fetch, 1-2ms).
                        let ticket = t_tasks.prepare_wait(task);
                        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000);
                        let res = t_tasks.wait_with_ticket(
                            &owner,
                            &mut reg,
                            ticket,
                            WaitKind::Short,
                            Some(dl),
                        );
                        assert!(matches!(res, WaitResult::Woken | WaitResult::TimedOut));
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                    }
                }
                reg.quiesce();
            }

            let _ = t_tasks.exit_task(owner, 0, &reg);
            my_iters
        }));
    }

    // Brief pager helper waking Short waiters cleanly.
    let p_tasks = Arc::clone(&tasks);
    let p_stop = Arc::clone(&stop_test);
    let pager = thread::spawn(move || {
        while !p_stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
            for &h in &short_task_handles {
                let _ = p_tasks.wake_task(h);
            }
        }
        for &h in &short_task_handles {
            let _ = p_tasks.wake_task(h);
        }
    });

    ready_barrier.wait();

    // Run 20 back-to-back stop_the_world + resume cycles!
    for round in 1..=20u64 {
        if round % 4 == 0 {
            // Let workers run briefly between bursts so all workloads interleave.
            thread::sleep(Duration::from_millis(3));
        }

        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(3), |task_h| {
                if let Some(flag) = kick_flags.get(&task_h.to_u64()) {
                    flag.store(true, Ordering::Release);
                    kick_count.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("stop_the_world must park all 8 mixed-workload tasks cleanly");

        assert!(stw.is_world_stopped());
        assert_eq!(guard.parked_count(), 8);

        // Verify ZERO worker execution occurs while WorldStoppedGuard is held!
        world_stopped_flag.store(true, Ordering::Release);
        let work_snapshot = work_counter.load(Ordering::Acquire);

        // Claim and inspect every single parked task safely!
        for &t in guard.parked_tasks() {
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Parked));
            assert!(!tasks.waiters().is_in_short_wait(t));
            let claim = guard
                .claim_task(t)
                .expect("every parked task must be claimable under WorldStoppedGuard");
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Claimed));
            assert!(tasks.general_regs_claimed(&claim).x[1] < 8);
        }

        if round % 5 == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            work_counter.load(Ordering::Acquire),
            work_snapshot,
            "zero tasks may execute while WorldStoppedGuard is held (round {round})"
        );
        world_stopped_flag.store(false, Ordering::Release);

        let epoch = guard.resume();
        assert_eq!(epoch, round);
        assert!(!stw.is_world_stopped());
    }

    // Stop workers and verify all 8 finish their work cleanly.
    stop_test.store(true, Ordering::Release);
    for flag in kick_flags.values() {
        flag.store(true, Ordering::Release);
    }
    let _ = tasks.futex_table().futex_wake(&tasks, futex_key, 16);
    for &h in &short_task_handles {
        let _ = tasks.wake_task(h);
    }

    let mut total_iters = 0u64;
    for w in workers {
        total_iters += w.join().unwrap();
    }
    pager.join().unwrap();

    assert_eq!(stw.stop_count(), 20);
    assert_eq!(stw.resume_epoch(), 20);
    assert!(kick_count.load(Ordering::Acquire) > 0);
    assert!(total_iters > 0);
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);
}

// ============================================================================
// 8. Package S3: Stuck `WaitKind::Short` Timeout Rollback & Guard Drop Safety
// ============================================================================

#[test]
fn s3_stw_stuck_short_wait_times_out_and_resumes_others_unharmed() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let stw = StopTheWorldCoordinator::new();

    let t_int = tasks
        .spawn_init_process(&coord_reg, TaskHandleSet::default())
        .unwrap();
    let tg = t_int.thread_group;
    let t_vcpu = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();
    let t_short = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();

    let int_h = t_int.task;
    let vcpu_h = t_vcpu.task;
    let short_h = t_short.task;

    let stop_workers = Arc::new(AtomicBool::new(false));
    let vcpu_kicked = Arc::new(AtomicBool::new(false));
    let vcpu_ticks = Arc::new(AtomicUsize::new(0));
    let short_completed = Arc::new(AtomicBool::new(false));

    // Worker 1: Interruptible waiter that parks on stop and resumes cleanly after rollback.
    let w_int = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_int.owner;
            while !t_stop.load(Ordering::Acquire) {
                let ticket = t_tasks.prepare_wait(int_h);
                let res = t_tasks.wait_with_ticket(
                    &owner,
                    &mut reg,
                    ticket,
                    WaitKind::Interruptible,
                    Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 100_000_000)),
                );
                if res == WaitResult::InterruptedByStop {
                    let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                    owner = o;
                }
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Worker 2: Running vCPU kicked via kick_vcpu.
    let w_vcpu = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        let t_kick = Arc::clone(&vcpu_kicked);
        let t_ticks = Arc::clone(&vcpu_ticks);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_vcpu.owner;
            while !t_stop.load(Ordering::Acquire) {
                t_kick.store(false, Ordering::Release);
                reg.while_offline(|| {
                    let s = Instant::now();
                    while !t_kick.load(Ordering::Acquire)
                        && !t_stop.load(Ordering::Acquire)
                        && s.elapsed() < Duration::from_millis(2)
                    {
                        core::hint::spin_loop();
                    }
                });
                t_ticks.fetch_add(1, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Worker 3: Stuck in WaitKind::Short until explicitly woken by simulated pager!
    let w_short = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        let t_done = Arc::clone(&short_completed);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_short.owner;
            let ticket = t_tasks.prepare_wait(short_h);
            let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
            assert_eq!(
                res,
                WaitResult::Woken,
                "WaitKind::Short MUST NEVER be aborted by STW timeout"
            );
            t_done.store(true, Ordering::Release);

            // Continue running and parking normally after the Short wait finishes.
            while !t_stop.load(Ordering::Acquire) {
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                thread::sleep(Duration::from_millis(1));
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Wait until Worker 3 is actively inside WaitKind::Short and Worker 1 is in Interruptible wait.
    while !tasks.waiters().is_in_short_wait(short_h)
        || !tasks.waiters().is_in_interruptible_wait(int_h)
    {
        thread::yield_now();
    }

    // Attempt STW with a 50ms timeout while Worker 3 holds WaitKind::Short -> MUST return TimedOut!
    let res = stw.stop_the_world(&tasks, &domain, Duration::from_millis(50), |h| {
        if h == vcpu_h {
            vcpu_kicked.store(true, Ordering::Release);
        }
    });
    assert!(matches!(res, Err(StopWorldError::TimedOut)));
    assert!(!stw.is_world_stopped());

    // Stop flags MUST be cleared on ALL tasks!
    assert!(!tasks.is_task_stop_requested(int_h));
    assert!(!tasks.is_task_stop_requested(vcpu_h));
    assert!(!tasks.is_task_stop_requested(short_h));
    for h in [int_h, vcpu_h, short_h] {
        let flags = tasks.tasks_table().is_live(h);
        assert!(flags);
        assert!(
            !tasks.is_task_stop_requested(h),
            "TASK_FLAG_STOP_REQUESTED ({TASK_FLAG_STOP_REQUESTED:#x}) must be cleared after rollback"
        );
    }

    // Worker 3's Short wait MUST still be alive & unharmed!
    assert!(!short_completed.load(Ordering::Acquire));
    assert!(tasks.waiters().is_in_short_wait(short_h));

    // Already-parked workers (like vcpu) MUST have resumed and continue making progress!
    let ticks_before = vcpu_ticks.load(Ordering::Acquire);
    let wait_start = Instant::now();
    while vcpu_ticks.load(Ordering::Acquire) <= ticks_before {
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "vCPU worker must resume after STW timeout rollback"
        );
        thread::sleep(Duration::from_millis(2));
    }

    // Now complete the Short wait -> Worker 3 completes unharmed!
    assert!(tasks.wake_task(short_h));
    while !short_completed.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // Follow-up STW now SUCCEEDS, and dropping WorldStoppedGuard WITHOUT explicit `.resume()`
    // still cleanly resumes all tasks and bumps resume_epoch!
    {
        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |h| {
                if h == vcpu_h {
                    vcpu_kicked.store(true, Ordering::Release);
                }
            })
            .expect("STW must succeed once Short wait has completed");
        assert_eq!(guard.parked_count(), 3);
        assert!(stw.is_world_stopped());
        // Drop guard directly (safety net!).
    }
    assert!(!stw.is_world_stopped());
    assert_eq!(stw.resume_epoch(), 1);

    stop_workers.store(true, Ordering::Release);
    vcpu_kicked.store(true, Ordering::Release);
    let _ = tasks.wake_task(int_h);
    w_int.join().unwrap();
    w_vcpu.join().unwrap();
    w_short.join().unwrap();
}

// ============================================================================
// 9. Package S5a Clock Rebase & Package S5b Clone `sandbox_epoch`
// ============================================================================

#[test]
fn s5a_clock_rebase_and_s5b_sandbox_epoch() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Verify signed offset arithmetic saturates cleanly without overflow.
    assert_eq!(apply_signed_offset(100, 50), 150);
    assert_eq!(apply_signed_offset(100, -40), 60);
    assert_eq!(apply_signed_offset(100, -500), 0);
    assert_eq!(apply_signed_offset(u64::MAX - 5, 100), u64::MAX);

    // 1. Positive monotonic offset (snapshot saved at 500s, restored on younger host):
    let saved_high = SnapshotClocks {
        monotonic_ns: 500_000_000_000,
        realtime_ns: 1_700_000_000_000_000_000,
        boottime_ns: 600_000_000_000,
    };
    let installed_pos = tasks.clock_rebase().rebase_from_snapshot(saved_high);
    assert!(installed_pos.monotonic_offset_ns > 0);
    assert_eq!(installed_pos.realtime_offset_ns, 0);

    let m1 = tasks.now_nanos(ClockId::Monotonic);
    let b1 = tasks.now_nanos(ClockId::Boottime);
    assert!(
        m1 >= saved_high.monotonic_ns,
        "rebased monotonic ({m1}) must never jump backwards below saved ({})",
        saved_high.monotonic_ns
    );
    assert!(
        b1 >= saved_high.boottime_ns,
        "rebased boottime ({b1}) must never jump backwards below saved ({})",
        saved_high.boottime_ns
    );
    thread::sleep(Duration::from_millis(10));
    let m2 = tasks.now_nanos(ClockId::Monotonic);
    assert!(
        m2 >= m1 + 8_000_000,
        "rebased monotonic must advance smoothly"
    );

    // Verify sleep_interruptible works accurately against the rebased monotonic clock!
    let mut sp = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let dl = tasks
        .clock_rebase()
        .deadline_after(ClockId::Monotonic, 20_000_000);
    assert!(dl.expiry_nanos >= saved_high.monotonic_ns);
    let start = Instant::now();
    assert_eq!(
        tasks.sleep_interruptible(&mut sp.owner, &mut thread, dl, 101),
        SleepResult::Completed
    );
    assert!(start.elapsed() >= Duration::from_millis(18));
    assert!(tasks.now_nanos(ClockId::Monotonic) >= dl.expiry_nanos);

    // 2. Negative monotonic offset (host monotonic jumped ahead of saved snapshot time):
    let cur_host_mono = ClockId::Monotonic.now_nanos();
    let saved_low = cur_host_mono.saturating_sub(5_000_000_000);
    let offsets_neg = ClockOffsets::for_restore(saved_low, saved_low, cur_host_mono, 0);
    assert!(offsets_neg.monotonic_offset_ns < 0);

    // Verify RestartRecord deadline adjustment on parked tasks during restore!
    let armed_dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 10_000_000_000);
    tasks
        .restart_record_mut(&mut sp.owner)
        .set_deadline(armed_dl);
    let parked = tasks.park_owner(sp.owner);
    let delta = ClockOffsets {
        monotonic_offset_ns: 2_000_000_000,
        realtime_offset_ns: 0,
        boottime_offset_ns: 3_000_000_000,
    };
    let adjusted_count = tasks.rebase_clocks_on_restore(offsets_neg, Some(delta));
    assert_eq!(adjusted_count, 1);
    let owner = tasks.resume_owner(parked);
    assert_eq!(
        tasks.restart_record(&owner).deadline(),
        Some(ClockRebase::adjust_deadline(armed_dl, delta))
    );

    // 3. S5b sandbox_epoch bump & clone-reset epoll notification:
    assert_eq!(tasks.sandbox_epoch(), 1);
    assert_eq!(tasks.bump_sandbox_epoch(), 2);
    assert_eq!(tasks.wait_table().sandbox_epoch(), 2);

    let q1 = tasks.wait_table().create_queue(&thread).unwrap();
    let q2 = tasks.wait_table().create_queue(&thread).unwrap();
    let e1 = tasks
        .wait_table()
        .attach(q1, WakeKind::Epoll { target: 1, key: 11 }, 0x1, 0, &thread)
        .unwrap();
    let e2 = tasks
        .wait_table()
        .attach(q2, WakeKind::Async { target: 2, key: 22 }, 0x1, 0, &thread)
        .unwrap();

    let mut deferred = DeferredList::new();
    let (new_epoch, notify_res) = tasks
        .bump_sandbox_epoch_and_notify_all(0x18, &thread, &mut deferred)
        .unwrap();
    assert_eq!(new_epoch, 3);
    assert_eq!(notify_res.deferred_wakes, 2);
    assert_eq!(tasks.wait_table().queue_sandbox_epoch(q1), Some(3));
    assert_eq!(tasks.wait_table().queue_sandbox_epoch(q2), Some(3));

    let mut seen = Vec::new();
    tasks.drain_deferred_list(&mut deferred, &thread, |act| seen.push(act));
    assert_eq!(seen.len(), 2);
    for act in &seen {
        match *act {
            DeferredAction::EpollWake {
                entry,
                sandbox_epoch,
                events,
                ..
            } => {
                assert_eq!(entry, e1);
                assert_eq!(sandbox_epoch, 3);
                assert_eq!(events, 0x18);
            }
            DeferredAction::AsyncWake {
                entry,
                sandbox_epoch,
                events,
                ..
            } => {
                assert_eq!(entry, e2);
                assert_eq!(sandbox_epoch, 3);
                assert_eq!(events, 0x18);
            }
            other => panic!("unexpected deferred action: {other:?}"),
        }
    }

    assert!(tasks.wait_table().destroy_queue(q1, &thread));
    assert!(tasks.wait_table().destroy_queue(q2, &thread));
    let _ = tasks.exit_task(owner, 0, &thread);
}

// ============================================================================
// 10. Audit Regressions: High #1 (unqueue vs requeue), Low #12 (Shared uaddr),
//     and Low #13 (robust-list overflow & PI-bit self-loop)
// ============================================================================

#[test]
fn regression_futex_unqueue_vs_concurrent_requeue_stress() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());

    let as_h = Handle::<AddressSpace>::from_raw_parts(77, 1);
    let mut leader = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = leader.thread_group;

    // Craft a same-bucket pair and a distinct-bucket pair.
    let base_addr = 0x7100_0000u64;
    let key_a = FutexKey::Private {
        address_space: as_h,
        uaddr: base_addr,
    };
    let bucket_a = tasks.futex_table().bucket_index(key_a);
    let mut key_same = None;
    let mut key_diff = None;
    for step in 1u64..4096 {
        let cand = FutexKey::Private {
            address_space: as_h,
            uaddr: base_addr + step * 4,
        };
        let b = tasks.futex_table().bucket_index(cand);
        if b == bucket_a && key_same.is_none() {
            key_same = Some(cand);
        } else if b != bucket_a && key_diff.is_none() {
            key_diff = Some(cand);
        }
        if key_same.is_some() && key_diff.is_some() {
            break;
        }
    }
    let key_same = key_same.expect("same-bucket key");
    let key_diff = key_diff.expect("diff-bucket key");
    mem.write_u32(key_a.addr(), 1);
    mem.write_u32(key_same.addr(), 1);
    mem.write_u32(key_diff.addr(), 1);

    // 6 waiters hammering ultra-short deadlines + stop interrupts (triggering
    // `unqueue_waiter` continuously) while 4 requeuers move them across same
    // and distinct buckets with `max_wake = 0` and `max_wake = 1`.
    let barrier = Arc::new(Barrier::new(10));
    let done = Arc::new(AtomicBool::new(false));
    // Both sides must be observed racing: requeues that moved or woke a queued waiter, and
    // waiters that left by timeout or stop (`unqueue_waiter`) while requeuers still ran.
    const OVERLAP_TARGET: usize = 32;
    let requeue_ops = Arc::new(AtomicUsize::new(0));
    let requeue_hits = Arc::new(AtomicUsize::new(0));
    let waiter_unqueues = Arc::new(AtomicUsize::new(0));
    let mut waiter_handles = Vec::new();
    let mut joins = Vec::new();

    for idx in 0..6usize {
        let mut w = tasks
            .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .unwrap();
        waiter_handles.push(w.task);
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_bar = Arc::clone(&barrier);
        let t_done = Arc::clone(&done);
        let t_cnt = Arc::clone(&waiter_unqueues);
        joins.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            let keys = [key_a, key_same, key_diff];
            let mut i = 0usize;
            t_bar.wait();
            while !t_done.load(Ordering::Acquire) {
                let k = keys[(idx + i) % keys.len()];
                // Ultra-short 50-150 us timeout forces constant `unqueue_waiter` racing requeues!
                let dl = ClockRebase::new()
                    .deadline_after(ClockId::Monotonic, 50_000 + ((i as u64 % 3) * 50_000));
                let res = t_tasks.futex_table().futex_wait(
                    &t_tasks,
                    &mut w.owner,
                    k,
                    1,
                    Some(dl),
                    t_mem.as_ref(),
                    &mut reg,
                );
                if res == Err(FutexError::InterruptedForStop) {
                    t_tasks.clear_task_stop(w.task);
                }
                let unqueued = matches!(
                    res,
                    Err(FutexError::InterruptedForStop) | Err(FutexError::Errno(Errno::ETIMEDOUT))
                );
                if unqueued && !t_done.load(Ordering::Acquire) {
                    t_cnt.fetch_add(1, Ordering::Release);
                }
                i += 1;
                if (i & 31) == 0 {
                    reg.quiesce();
                }
            }
            let _ = t_tasks.exit_task(w.owner, 0, &reg);
        }));
    }

    let waiter_handles = Arc::new(waiter_handles);
    for ridx in 0..4usize {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_bar = Arc::clone(&barrier);
        let t_ops = Arc::clone(&requeue_ops);
        let t_hits = Arc::clone(&requeue_hits);
        let t_cnt = Arc::clone(&waiter_unqueues);
        let t_wh = Arc::clone(&waiter_handles);
        joins.push(thread::spawn(move || {
            let _reg = t_domain.register();
            let pairs = match ridx {
                0 => [(key_a, key_diff), (key_diff, key_a)],
                1 => [(key_diff, key_a), (key_a, key_same)],
                2 => [(key_same, key_a), (key_same, key_diff)],
                _ => [(key_diff, key_same), (key_a, key_diff)],
            };
            t_bar.wait();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut iter = 0usize;
            while iter < 400
                || ((t_hits.load(Ordering::Acquire) < OVERLAP_TARGET
                    || t_cnt.load(Ordering::Acquire) < OVERLAP_TARGET)
                    && Instant::now() < deadline)
            {
                let (src, dst) = pairs[iter & 1];
                // Mix pure requeue (`max_wake = 0`) and wake+requeue (`max_wake = 1`).
                let max_wake = (iter & 1) as u32;
                let moved = t_tasks.futex_table().futex_cmp_requeue(
                    &t_tasks,
                    src,
                    dst,
                    max_wake,
                    4,
                    1,
                    t_mem.as_ref(),
                );
                if matches!(moved, Ok(n) if n > 0) {
                    t_hits.fetch_add(1, Ordering::Release);
                }
                if (iter & 15) == 0 {
                    let target = t_wh[(ridx + iter) % t_wh.len()];
                    t_tasks.request_task_stop(target);
                }
                t_ops.fetch_add(1, Ordering::Relaxed);
                iter += 1;
                if iter >= 400 && (iter & 15) == 0 {
                    thread::yield_now();
                }
            }
        }));
    }

    for j in joins.drain(6..) {
        j.join().unwrap();
    }
    done.store(true, Ordering::Release);
    for &wh in waiter_handles.iter() {
        tasks.clear_task_stop(wh);
    }
    let _ = tasks.futex_table().futex_wake(&tasks, key_a, 16);
    let _ = tasks.futex_table().futex_wake(&tasks, key_same, 16);
    let _ = tasks.futex_table().futex_wake(&tasks, key_diff, 16);
    for j in joins {
        j.join().unwrap();
    }
    assert!(requeue_ops.load(Ordering::Acquire) >= 1600);
    let hits = requeue_hits.load(Ordering::Acquire);
    let unqueues = waiter_unqueues.load(Ordering::Acquire);
    assert!(
        hits >= OVERLAP_TARGET && unqueues >= OVERLAP_TARGET,
        "no observed overlap: {hits} requeues hit a queued waiter, {unqueues} waiters unqueued while requeuers ran"
    );
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);

    // Low #12: Shared-futex `InterruptedForStop` preserves guest virtual `uaddr` in `args[0]`
    // (not overwritten with backing `offset`!).
    let shared_uaddr = 0x7200_3400u64;
    let shared_offset = 0x400u64;
    let shared_key = FutexKey::Shared {
        backing_id: 0xABCD,
        offset: shared_offset,
    };
    mem.write_u32(shared_uaddr, 7);
    let leader_task = leader.task;
    let s_tasks = Arc::clone(&tasks);
    let stopper = thread::spawn(move || {
        while !s_tasks.waiters().is_in_interruptible_wait(leader_task) {
            thread::yield_now();
        }
        s_tasks.request_task_stop(leader_task);
    });
    let res = tasks.futex_table().futex_wait_bitset_at(
        &tasks,
        &mut leader.owner,
        shared_key,
        shared_uaddr,
        7,
        0x55,
        None,
        mem.as_ref(),
        &mut main_thread,
    );
    stopper.join().unwrap();
    tasks.clear_task_stop(leader_task);
    assert_eq!(res, Err(FutexError::InterruptedForStop));
    assert_eq!(
        tasks.restart_record(&leader.owner).args[0],
        shared_uaddr,
        "Shared futex restart record args[0] must preserve guest virtual uaddr"
    );
    assert_eq!(tasks.restart_record(&leader.owner).args[1], shared_offset);
    assert_eq!(tasks.restart_record(&leader.owner).pinned_aux, 0xABCD);
    assert_eq!(tasks.restart_record(&leader.owner).args[3], 0x55);

    // Low #13: Robust-list overflow (`head = u64::MAX - 4`) returns cleanly without wrap,
    // and PI-bit self-loop (`curr -> curr | 1`) terminates immediately on iteration 1!
    let overflow_state = RobustListState::new(u64::MAX - 4, ROBUST_LIST_HEAD_SIZE).unwrap();
    let r_overflow = tasks.futex_table().exit_robust_list(
        &tasks,
        leader.tid,
        as_h,
        overflow_state,
        mem.as_ref(),
    );
    assert_eq!(r_overflow.entries_walked, 0);

    let pi_head = 0x8100_0000u64;
    let pi_node = 0x8100_0100u64;
    mem.write_u64(pi_head, pi_node);
    mem.write_u64(pi_head + 8, (-8i64) as u64);
    mem.write_u64(pi_head + 16, 0);
    // Point `pi_node.next` back to `pi_node | 1` (PI-bit self-loop!).
    mem.write_u64(pi_node, pi_node | 1);
    mem.write_u32(pi_node - 8, 0);
    let pi_report = tasks.futex_table().exit_robust_list(
        &tasks,
        leader.tid,
        as_h,
        RobustListState::new(pi_head, ROBUST_LIST_HEAD_SIZE).unwrap(),
        mem.as_ref(),
    );
    assert_eq!(
        pi_report.entries_walked, 1,
        "PI-bit self-loop must break immediately after 1 entry instead of looping ROBUST_LIST_LIMIT times"
    );

    let _ = tasks.exit_task(leader.owner, 0, &main_thread);
}

// ============================================================================
// 11. Audit Regressions: High #2 (`Duration::MAX` & Rule H1), High #3 (exiting
//     barrier), High #4 (STW panic rollback & mutex poison recovery)
// ============================================================================

#[test]
fn regression_stw_duration_max_panic_recovery_and_concurrent_exit() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let stw = Arc::new(StopTheWorldCoordinator::new());

    let leader = tasks
        .spawn_init_process(&coord_reg, TaskHandleSet::default())
        .unwrap();
    let tg = leader.thread_group;
    let w_sp = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();

    let stop_flag = Arc::new(AtomicBool::new(false));
    let kick_flag = Arc::new(AtomicBool::new(false));
    let hold_in_guest = Arc::new(AtomicBool::new(false));
    let held_in_guest = Arc::new(AtomicBool::new(false));
    let ticks = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(Barrier::new(2));

    let worker = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_flag);
        let t_kick = Arc::clone(&kick_flag);
        let t_hold = Arc::clone(&hold_in_guest);
        let t_held = Arc::clone(&held_in_guest);
        let t_ticks = Arc::clone(&ticks);
        let t_ready = Arc::clone(&ready);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = w_sp.owner;
            t_ready.wait();
            while !t_stop.load(Ordering::Acquire) {
                t_kick.store(false, Ordering::Release);
                reg.while_offline(|| {
                    let s = Instant::now();
                    while !t_kick.load(Ordering::Acquire) && !t_stop.load(Ordering::Acquire) {
                        if t_hold.load(Ordering::Acquire) {
                            t_held.store(true, Ordering::Release);
                        } else if s.elapsed() >= Duration::from_millis(2) {
                            break;
                        }
                        core::hint::spin_loop();
                    }
                    t_held.store(false, Ordering::Release);
                });
                t_ticks.fetch_add(1, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Keep leader parked cleanly in its own thread so all tasks can participate in STW.
    let leader_kick = Arc::new(AtomicBool::new(false));
    let leader_worker = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_flag);
        let t_kick = Arc::clone(&leader_kick);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = leader.owner;
            while !t_stop.load(Ordering::Acquire) {
                let ticket = t_tasks.prepare_wait(leader.task);
                let _ = t_tasks.wait_with_ticket(
                    &owner,
                    &mut reg,
                    ticket,
                    WaitKind::Interruptible,
                    Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 10_000_000)),
                );
                let _ = t_kick.swap(false, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    ready.wait();

    // 1. High #2: `Duration::MAX` MUST NOT panic with `Instant + Duration` overflow!
    {
        let guard = stw
            .stop_the_world_with_caller(&tasks, &domain, Some(&coord_reg), Duration::MAX, |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .expect("stop_the_world_with_caller(Duration::MAX) must succeed cleanly");
        assert_eq!(guard.parked_count(), 2);
        guard.resume();
    }

    // Hold `worker` inside its simulated vCPU execution (`while_offline`) so it
    // cannot park voluntarily before `stop_the_world` reaches `kick_vcpu`,
    // making the `kick_vcpu` panic path 100% deterministic under any scheduling.
    hold_in_guest.store(true, Ordering::Release);
    while !held_in_guest.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // 2. High #4a: Panic inside `kick_vcpu` triggers RAII rollback guard, clears
    //    stop flags, resumes parked tasks, and leaves `stw_mutex` usable!
    let panic_res = catch_unwind(AssertUnwindSafe(|| {
        let _ = stw.stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
            panic!("simulated kick_vcpu panic");
        });
    }));
    hold_in_guest.store(false, Ordering::Release);
    assert!(panic_res.is_err());
    assert!(!stw.is_world_stopped());
    assert!(!tasks.is_task_stop_requested(w_sp.task));
    assert!(!tasks.is_task_stop_requested(leader.task));

    // Confirm worker was NOT left frozen after `kick_vcpu` panic!
    let before = ticks.load(Ordering::Acquire);
    let wait_s = Instant::now();
    while ticks.load(Ordering::Acquire) <= before {
        assert!(
            wait_s.elapsed() < Duration::from_secs(2),
            "worker must resume after kick_vcpu panic rollback"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // 3. High #4b: Panic while holding `WorldStoppedGuard` runs `Drop` resume AND
    //    does NOT poison `stw_mutex` for future stops!
    let guard_panic = catch_unwind(AssertUnwindSafe(|| {
        let _guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .unwrap();
        panic!("simulated panic while holding WorldStoppedGuard");
    }));
    assert!(guard_panic.is_err());
    assert!(!stw.is_world_stopped());

    // Subsequent STW call MUST recover from the poisoned mutex and succeed!
    {
        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .expect("STW must recover after prior panic while holding WorldStoppedGuard");
        assert_eq!(guard.parked_count(), 2);
        guard.resume();
    }

    // 4. High #3: Concurrent task exits racing STW must NEVER let STW return
    //    `WorldStoppedGuard` while an exiting task is still mutating tables!
    let exit_churn_stop = Arc::new(AtomicBool::new(false));
    let churn_thread = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&exit_churn_stop);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            while !t_stop.load(Ordering::Acquire) {
                if let Ok(sp) =
                    t_tasks.clone_thread(tg, SigSet::EMPTY, &reg, TaskHandleSet::default())
                {
                    let _ = t_tasks.exit_task(sp.owner, 0, &reg);
                }
                let _ = reg.park_if_requested(|| {});
                reg.quiesce();
                thread::yield_now();
            }
        })
    };

    for _ in 0..10 {
        let guard = stw
            .stop_the_world_with_caller(
                &tasks,
                &domain,
                Some(&coord_reg),
                Duration::from_secs(2),
                |_| {
                    kick_flag.store(true, Ordering::Release);
                    leader_kick.store(true, Ordering::Release);
                },
            )
            .expect("STW must cleanly wait for any exiting_in_flight task");
        // While WorldStoppedGuard is held (and churn_thread parked or quiescent),
        // every parked task must be cleanly Parked and claimable!
        for &t in guard.parked_tasks() {
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Parked));
            assert!(guard.claim_task(t).is_some());
        }
        guard.resume();
        thread::sleep(Duration::from_millis(1));
    }

    exit_churn_stop.store(true, Ordering::Release);
    churn_thread.join().unwrap();

    stop_flag.store(true, Ordering::Release);
    kick_flag.store(true, Ordering::Release);
    leader_kick.store(true, Ordering::Release);
    let _ = tasks.wake_task(leader.task);
    worker.join().unwrap();
    leader_worker.join().unwrap();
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

#[test]
fn clock_rebase_delegates_to_vvar_clock_source_and_falls_back_cleanly() {
    use core::sync::atomic::AtomicBool;
    use rvisor_kernel_task::VvarClockSource;

    let _host = common::test_host();

    struct MockVvar {
        active: AtomicBool,
        mono_ns: u64,
        real_ns: u64,
    }
    impl VvarClockSource for MockVvar {
        fn now_nanos(&self, clock: ClockId) -> Option<u64> {
            if !self.active.load(Ordering::Acquire) {
                return None;
            }
            match clock {
                ClockId::Monotonic | ClockId::MonotonicRaw | ClockId::MonotonicCoarse => {
                    Some(self.mono_ns)
                }
                ClockId::Realtime | ClockId::RealtimeCoarse => Some(self.real_ns),
                ClockId::Boottime => None,
            }
        }
    }

    let rebase = ClockRebase::from_offsets(ClockOffsets {
        monotonic_offset_ns: 100_000_000,
        realtime_offset_ns: 0,
        boottime_offset_ns: 350_000_000,
    });
    let mock = Arc::new(MockVvar {
        active: AtomicBool::new(true),
        mono_ns: 9_000_000_000,
        real_ns: 1_800_000_000_000_000_000,
    });
    assert!(rebase.set_vdso_clock_source(Arc::clone(&mock) as Arc<dyn VvarClockSource>));
    // OnceLock rejects a second installation.
    assert!(!rebase.set_vdso_clock_source(Arc::clone(&mock) as Arc<dyn VvarClockSource>));

    // Active: now_nanos serves from VvarClockSource, Boottime adds (boottime_off - mono_off).
    assert_eq!(rebase.now_nanos(ClockId::Monotonic), 9_000_000_000);
    assert_eq!(rebase.now_nanos(ClockId::MonotonicRaw), 9_000_000_000);
    assert_eq!(rebase.now_nanos(ClockId::MonotonicCoarse), 9_000_000_000);
    assert_eq!(
        rebase.now_nanos(ClockId::Realtime),
        1_800_000_000_000_000_000
    );
    assert_eq!(
        rebase.now_nanos(ClockId::RealtimeCoarse),
        1_800_000_000_000_000_000
    );
    assert_eq!(rebase.now_nanos(ClockId::Boottime), 9_250_000_000);

    // host_now_nanos always bypasses VvarClockSource.
    assert_ne!(rebase.host_now_nanos(ClockId::Monotonic), 9_000_000_000);

    // Frozen/fallback (returns None): seamlessly falls back to host_now_nanos.
    mock.active.store(false, Ordering::Release);
    let host_mono = rebase.host_now_nanos(ClockId::Monotonic);
    let fallback_mono = rebase.now_nanos(ClockId::Monotonic);
    assert!(
        fallback_mono >= host_mono && fallback_mono.saturating_sub(host_mono) < 1_000_000_000,
        "fallback monotonic {fallback_mono} must match host_now_nanos {host_mono}"
    );
    let host_boot = rebase.host_now_nanos(ClockId::Boottime);
    let fallback_boot = rebase.now_nanos(ClockId::Boottime);
    assert!(
        fallback_boot >= host_boot && fallback_boot.saturating_sub(host_boot) < 1_000_000_000,
        "fallback boottime {fallback_boot} must match host_now_nanos {host_boot}"
    );
}

#[test]
fn futex_wake_op_ops_cmps_sign_ext_buckets_and_errors() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());
    mem.assert_bucket_lock_held.store(true, Ordering::Release);

    let as_h = Handle::<AddressSpace>::from_raw_parts(19, 1);
    let root = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();

    let uaddr1 = 0x6000_1000u64;
    let uaddr2 = 0x6000_2000u64;
    let key1 = FutexKey::Private {
        address_space: as_h,
        uaddr: uaddr1,
    };
    let key2 = FutexKey::Private {
        address_space: as_h,
        uaddr: uaddr2,
    };
    mem.write_u32(uaddr1, 1);
    mem.write_u32(uaddr2, 0);

    // 1. All 5 atomic ops + FUTEX_OP_OPARG_SHIFT + negative 12-bit signed oparg.
    let op_cases: &[(u32, u32, i32, u32)] = &[
        // (initial, op, oparg, expected_after)
        (0x1234_5678, FUTEX_OP_SET, 42, 42),
        (0x1234_5678, FUTEX_OP_SET, -1, 0xffff_ffff),
        (0x1234_5678, FUTEX_OP_SET, -2048, (-2048i32) as u32),
        (10, FUTEX_OP_ADD, 5, 15),
        (10, FUTEX_OP_ADD, -3, 7),
        (1, FUTEX_OP_ADD, -2, 0xffff_ffff),
        (0x00f0, FUTEX_OP_OR, 0x000f, 0x00ff),
        (0x00ff, FUTEX_OP_ANDN, 0x000f, 0x00f0),
        (0x00ff, FUTEX_OP_XOR, 0x00aa, 0x0055),
        // FUTEX_OP_OPARG_SHIFT: 1 << (oparg & 31)
        (0, FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 0, 1),
        (0, FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 5, 1 << 5),
        (0, FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 31, 1u32 << 31),
        (0, FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, -1, 1u32 << 31),
        (0x0000_0001, FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 4, 0x11),
        (0x0000_00ff, FUTEX_OP_ANDN | FUTEX_OP_OPARG_SHIFT, 3, 0xf7),
    ];
    for &(init, op, oparg, expected_after) in op_cases {
        mem.write_u32(uaddr2, init);
        let val3 = futex_wake_op_val3(op, oparg, FUTEX_OP_CMP_EQ, 0);
        let woken = tasks
            .futex_table()
            .futex_wake_op(&tasks, key1, key2, 1, 1, val3, mem.as_ref())
            .expect("valid FUTEX_WAKE_OP must succeed");
        assert_eq!(woken, 0);
        assert_eq!(
            mem.read_u32(uaddr2),
            expected_after,
            "op={op:#x} oparg={oparg} init={init:#x}"
        );
    }

    // 2. Invalid op / invalid cmp -> ENOSYS without mutating *uaddr2.
    mem.write_u32(uaddr2, 0xdead_beef);
    for bad_op in [5u32, 6, 7, 5 | FUTEX_OP_OPARG_SHIFT] {
        let val3 = futex_wake_op_val3(bad_op, 1, FUTEX_OP_CMP_EQ, 0);
        assert_eq!(
            tasks
                .futex_table()
                .futex_wake_op(&tasks, key1, key2, 1, 1, val3, mem.as_ref()),
            Err(FutexError::Errno(Errno::ENOSYS))
        );
        assert_eq!(mem.read_u32(uaddr2), 0xdead_beef);
    }
    for bad_cmp in [6u32, 7, 15] {
        let val3 = futex_wake_op_val3(FUTEX_OP_SET, 1, bad_cmp, 0);
        assert_eq!(
            tasks
                .futex_table()
                .futex_wake_op(&tasks, key1, key2, 1, 1, val3, mem.as_ref()),
            Err(FutexError::Errno(Errno::ENOSYS))
        );
        assert_eq!(mem.read_u32(uaddr2), 0xdead_beef);
    }

    // 3. Misaligned keys / uaddr2 -> EINVAL.
    let valid_val3 = futex_wake_op_val3(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 0);
    assert_eq!(
        tasks.futex_table().futex_wake_op(
            &tasks,
            FutexKey::Private {
                address_space: as_h,
                uaddr: uaddr1 + 2,
            },
            key2,
            1,
            1,
            valid_val3,
            mem.as_ref(),
        ),
        Err(FutexError::Errno(Errno::EINVAL))
    );
    assert_eq!(
        tasks.futex_table().futex_wake_op(
            &tasks,
            key1,
            FutexKey::Private {
                address_space: as_h,
                uaddr: uaddr2 + 2,
            },
            1,
            1,
            valid_val3,
            mem.as_ref(),
        ),
        Err(FutexError::Errno(Errno::EINVAL))
    );

    // 4. WouldFault on uaddr2 drops all bucket locks (both cross-bucket and same-bucket).
    mem.set_page_resident(uaddr2, false);
    assert_eq!(
        tasks
            .futex_table()
            .futex_wake_op(&tasks, key1, key2, 1, 1, valid_val3, mem.as_ref()),
        Err(FutexError::WouldFault(uaddr2))
    );
    assert_eq!(held_lock_count(), 0);
    assert_eq!(
        tasks
            .futex_table()
            .futex_wake_op(&tasks, key2, key2, 1, 1, valid_val3, mem.as_ref()),
        Err(FutexError::WouldFault(uaddr2))
    );
    assert_eq!(held_lock_count(), 0);
    mem.set_page_resident(uaddr2, true);

    // Helper to spawn a thread blocked in `futex_wait` on `key` (expected value = `exp`).
    let spawn_waiter = |key: FutexKey, exp: u32| {
        let child = tasks
            .clone_thread_with_options(&root.owner, ThreadCloneOptions::default(), &main_thread)
            .unwrap();
        let tid_h = child.task;
        let mut owner = child.owner;
        let t_arc = Arc::clone(&tasks);
        let m_arc = Arc::clone(&mem);
        let d_arc = Arc::clone(&domain);
        let jh = thread::spawn(move || {
            let mut reg = d_arc.register();
            let r = t_arc.futex_table().futex_wait(
                &t_arc,
                &mut owner,
                key,
                exp,
                None,
                m_arc.as_ref(),
                &mut reg,
            );
            let _ = t_arc.exit_task(owner, 0, &reg);
            r
        });
        let dl = Instant::now() + Duration::from_secs(5);
        while !tasks.waiters().is_in_interruptible_wait(tid_h) {
            assert!(Instant::now() < dl, "waiter failed to park");
            thread::sleep(Duration::from_millis(1));
        }
        jh
    };

    // 5. All 6 signed comparisons including negative 12-bit signed cmparg and negative oldval.
    let cmp_cases: &[(u32, u32, i32, bool)] = &[
        // (oldval as u32, cmp, cmparg, should_wake_key2)
        ((-5i32) as u32, FUTEX_OP_CMP_EQ, -5, true),
        ((-5i32) as u32, FUTEX_OP_CMP_EQ, -4, false),
        ((-5i32) as u32, FUTEX_OP_CMP_NE, -4, true),
        ((-5i32) as u32, FUTEX_OP_CMP_NE, -5, false),
        ((-2i32) as u32, FUTEX_OP_CMP_LT, -1, true),
        ((-1i32) as u32, FUTEX_OP_CMP_LT, -1, false),
        ((-1i32) as u32, FUTEX_OP_CMP_LT, 0, true),
        ((-1i32) as u32, FUTEX_OP_CMP_LE, -1, true),
        (0, FUTEX_OP_CMP_LE, -1, false),
        (0, FUTEX_OP_CMP_GT, -1, true),
        ((-1i32) as u32, FUTEX_OP_CMP_GT, -1, false),
        ((-1i32) as u32, FUTEX_OP_CMP_GE, -1, true),
        ((-2i32) as u32, FUTEX_OP_CMP_GE, -1, false),
        ((-2048i32) as u32, FUTEX_OP_CMP_EQ, -2048, true),
        (2047, FUTEX_OP_CMP_GE, 2047, true),
    ];
    for &(oldval, cmp, cmparg, expect_wake2) in cmp_cases {
        mem.write_u32(uaddr1, 1);
        mem.write_u32(uaddr2, oldval);
        let w1 = spawn_waiter(key1, 1);
        let w2 = spawn_waiter(key2, oldval);
        let val3 = futex_wake_op_val3(FUTEX_OP_ADD, 1, cmp, cmparg);
        let woken = tasks
            .futex_table()
            .futex_wake_op(&tasks, key1, key2, 1, 1, val3, mem.as_ref())
            .unwrap();
        assert_eq!(mem.read_u32(uaddr2), oldval.wrapping_add(1));
        assert_eq!(w1.join().unwrap(), Ok(()));
        if expect_wake2 {
            assert_eq!(woken, 2, "cmp={cmp} old={} cmparg={cmparg}", oldval as i32);
            assert_eq!(w2.join().unwrap(), Ok(()));
        } else {
            assert_eq!(woken, 1, "cmp={cmp} old={} cmparg={cmparg}", oldval as i32);
            assert_eq!(tasks.futex_table().futex_wake(&tasks, key2, 1).unwrap(), 1);
            assert_eq!(w2.join().unwrap(), Ok(()));
        }
    }

    // 6. Both bucket orderings (`key1 != key2`, forward and reversed) + wake-count clamping.
    for (k_a, a_addr, k_b, b_addr) in [(key1, uaddr1, key2, uaddr2), (key2, uaddr2, key1, uaddr1)] {
        mem.write_u32(a_addr, 7);
        mem.write_u32(b_addr, 10);
        let wa1 = spawn_waiter(k_a, 7);
        let wa2 = spawn_waiter(k_a, 7);
        let wb1 = spawn_waiter(k_b, 10);
        let wb2 = spawn_waiter(k_b, 10);

        // max_wake1 = 1, max_wake2 = 1 -> wakes 1 on k_a and 1 on k_b (clamped).
        let val3 = futex_wake_op_val3(FUTEX_OP_SET, 20, FUTEX_OP_CMP_EQ, 10);
        let woken = tasks
            .futex_table()
            .futex_wake_op(&tasks, k_a, k_b, 1, 1, val3, mem.as_ref())
            .unwrap();
        assert_eq!(woken, 2);
        assert_eq!(mem.read_u32(b_addr), 20);

        // max_wake1 = 0, max_wake2 = 0 -> wakes 0, still updates *b_addr.
        let val3_zero = futex_wake_op_val3(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_EQ, 20);
        let woken_zero = tasks
            .futex_table()
            .futex_wake_op(&tasks, k_a, k_b, 0, 0, val3_zero, mem.as_ref())
            .unwrap();
        assert_eq!(woken_zero, 0);
        assert_eq!(mem.read_u32(b_addr), 21);

        // Drain the remaining 1 waiter on k_a and 1 waiter on k_b.
        let val3_rest = futex_wake_op_val3(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 21);
        let woken_rest = tasks
            .futex_table()
            .futex_wake_op(&tasks, k_a, k_b, 10, 10, val3_rest, mem.as_ref())
            .unwrap();
        assert_eq!(woken_rest, 2);
        assert_eq!(wa1.join().unwrap(), Ok(()));
        assert_eq!(wa2.join().unwrap(), Ok(()));
        assert_eq!(wb1.join().unwrap(), Ok(()));
        assert_eq!(wb2.join().unwrap(), Ok(()));
    }

    // 7. Same key (`key1 == key2`): wakes max_wake1 then if cmp true wakes max_wake2 additional.
    mem.write_u32(uaddr1, 33);
    let ws1 = spawn_waiter(key1, 33);
    let ws2 = spawn_waiter(key1, 33);
    let ws3 = spawn_waiter(key1, 33);
    let val3_same = futex_wake_op_val3(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_EQ, 33);
    let woken_same = tasks
        .futex_table()
        .futex_wake_op(&tasks, key1, key1, 1, 1, val3_same, mem.as_ref())
        .unwrap();
    assert_eq!(woken_same, 2);
    assert_eq!(mem.read_u32(uaddr1), 34);
    assert_eq!(tasks.futex_table().futex_wake(&tasks, key1, 10).unwrap(), 1);
    assert_eq!(ws1.join().unwrap(), Ok(()));
    assert_eq!(ws2.join().unwrap(), Ok(()));
    assert_eq!(ws3.join().unwrap(), Ok(()));

    let _ = tasks.exit_task(root.owner, 0, &main_thread);
}

/// A waker that spins on `FUTEX_WAKE` until it has woken one waiter meets the
/// waiter between queueing itself and going to sleep. A wake that is counted
/// and then lost ends the round at the deadline, where the wait still reports
/// the wake, so the test times each round.
#[test]
fn stress_futex_wake_is_not_lost_against_a_waiter_going_to_sleep() {
    const ROUNDS: usize = 10_000;
    const DEADLINE: Duration = Duration::from_secs(20);
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());
    let address_space = Handle::<AddressSpace>::from_raw_parts(10, 1);
    let init = tasks
        .spawn_init_process(
            &main_thread,
            TaskHandleSet {
                address_space,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let mut owner = init.owner;
    let uaddr = 0x4000_1000u64;
    let key = FutexKey::Private {
        address_space,
        uaddr,
    };
    mem.write_u32(uaddr, 42);

    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let t_mem = Arc::clone(&mem);
    let waiter = thread::spawn(move || {
        let mut reg = t_domain.register();
        for round in 0..ROUNDS {
            let began = Instant::now();
            let deadline = t_tasks
                .clock_rebase()
                .deadline_after(ClockId::Monotonic, DEADLINE.as_nanos() as u64);
            let res = t_tasks.futex_table().futex_wait(
                &t_tasks,
                &mut owner,
                key,
                42,
                Some(deadline),
                t_mem.as_ref(),
                &mut reg,
            );
            assert_eq!(res, Ok(()), "round {round}");
            assert!(began.elapsed() < DEADLINE, "round {round}: wake-up lost");
        }
        let _ = t_tasks.exit_task(owner, 0, &reg);
    });

    let mut woken = 0;
    let mut spins = 0u32;
    while woken < ROUNDS && !waiter.is_finished() {
        if tasks.futex_table().futex_wake(&tasks, key, 1) == Ok(1) {
            woken += 1;
            continue;
        }
        spins += 1;
        if spins.is_multiple_of(256) {
            thread::yield_now();
        }
        core::hint::spin_loop();
    }
    waiter.join().unwrap();
    assert_eq!(woken, ROUNDS, "a wait returned without a wake");
}
