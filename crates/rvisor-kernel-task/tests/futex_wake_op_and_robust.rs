#![forbid(unsafe_code)]

//! Package F7 futex tests: robust list exit cleanup, FUTEX_WAKE_OP, and wake/sleep stress.

mod common;
mod futex_stw_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use futex_stw_common::MockFutexMem;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_table::{Handle, QuiescenceDomain, held_lock_count};
use rvisor_kernel_task::{
    ClockId, FUTEX_OP_ADD, FUTEX_OP_ANDN, FUTEX_OP_CMP_EQ, FUTEX_OP_CMP_GE, FUTEX_OP_CMP_GT,
    FUTEX_OP_CMP_LE, FUTEX_OP_CMP_LT, FUTEX_OP_CMP_NE, FUTEX_OP_OPARG_SHIFT, FUTEX_OP_OR,
    FUTEX_OP_SET, FUTEX_OP_XOR, FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS, FutexError,
    FutexKey, ROBUST_LIST_HEAD_SIZE, RobustListState, TaskHandleSet, TaskTables,
    ThreadCloneOptions, futex_wake_op_val3,
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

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
