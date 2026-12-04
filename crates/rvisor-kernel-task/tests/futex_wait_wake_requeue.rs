#![forbid(unsafe_code)]

//! Package F7 futex tests: wait/wake/bitset, WouldFault lock drop, CMP_REQUEUE, and unqueue races.

mod common;
mod futex_stw_common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use futex_stw_common::MockFutexMem;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo, SigSet};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_table::{Handle, QuiescenceDomain, held_lock_count, is_holding_lock_level};
use rvisor_kernel_task::{
    ClockId, ClockRebase, FUTEX_BITSET_MATCH_ANY, FutexError, FutexKey, ROBUST_LIST_HEAD_SIZE,
    RobustListState, TaskHandleSet, TaskTables,
};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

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
