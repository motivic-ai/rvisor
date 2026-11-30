#![forbid(unsafe_code)]

//! Acceptance tests for Package R7d (`write` console sink, `clock_gettime`,
//! `nanosleep` in `rvisor-kernel-sys/src/sys/`).

mod common;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, CLOCK_REALTIME, NANOS_PER_SEC, Timespec};
use rvisor_kernel_arch::arm64::syscall;
use rvisor_kernel_core::host;
use rvisor_kernel_sys::{
    RestartKind, SyscallArgs, SyscallOutcome, dispatch_syscall_arm64, lookup_syscall_arm64,
    lookup_syscall_x86_64,
};
use rvisor_kernel_task::ClockId;

use common::{PAGE_U64, TestKernelEnv};

fn encode_timespec(ts: Timespec) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&ts.tv_sec.to_le_bytes());
    buf[8..16].copy_from_slice(&ts.tv_nsec.to_le_bytes());
    buf
}

fn decode_timespec(buf: &[u8; 16]) -> Timespec {
    Timespec {
        tv_sec: i64::from_le_bytes(buf[0..8].try_into().unwrap()),
        tv_nsec: i64::from_le_bytes(buf[8..16].try_into().unwrap()),
    }
}

#[test]
fn r7d_write_routes_stdout_stderr_to_host_console_and_rejects_other_fds() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_WRITE as usize)
            .unwrap()
            .name,
        "write"
    );
    assert_eq!(lookup_syscall_x86_64(1).unwrap().name, "write");

    let mut env = TestKernelEnv::new_stub();
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_clone = Arc::clone(&captured);
    let _console_guard = common::install_console_sink(Arc::new(move |bytes| {
        cap_clone.lock().unwrap().extend_from_slice(bytes);
    }));

    // Map 3 pages so we can also test bounded multi-chunk (> 4096 bytes) writes.
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            3 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap write buffer");

    let msg1 = b"hello stdout\n";
    let msg2 = b"hello stderr\n";
    let large_msg = vec![b'X'; 5000];
    env.mm.copy_out(env.as_handle, buf_va, msg1).unwrap();
    env.mm.copy_out(env.as_handle, buf_va + 64, msg2).unwrap();
    env.mm
        .copy_out(env.as_handle, buf_va + PAGE_U64, &large_msg)
        .unwrap();

    {
        let mut ctx = env.make_ctx();
        // fd 1 (stdout)
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_WRITE as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, buf_va, msg1.len() as u64, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(msg1.len() as u64)
        );
        // fd 2 (stderr)
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_WRITE as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [2, buf_va + 64, msg2.len() as u64, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(msg2.len() as u64)
        );
        // Multi-chunk write (> 4096 bytes)
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_WRITE as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, buf_va + PAGE_U64, large_msg.len() as u64, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(large_msg.len() as u64)
        );
        // Zero-length write succeeds returning 0.
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_WRITE as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, buf_va, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
        // Unmapped guest pointer -> -EFAULT.
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_WRITE as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, 0x1000, 16, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
        // Any fd other than 1 or 2 -> -EBADF.
        for bad_fd in [0u64, 3, 42, u64::MAX] {
            assert_eq!(
                dispatch_syscall_arm64(
                    syscall::SYS_WRITE as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [bad_fd, buf_va, 4, 0, 0, 0]
                    }
                ),
                SyscallOutcome::Error(Errno::EBADF)
            );
        }
    }

    let mut expected = Vec::new();
    expected.extend_from_slice(msg1);
    expected.extend_from_slice(msg2);
    expected.extend_from_slice(&large_msg);
    assert_eq!(*captured.lock().unwrap(), expected);

    env.teardown();
}

#[test]
fn r7d_clock_gettime_reads_host_clocks_and_marks_guest_page_dirty() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_CLOCK_GETTIME as usize)
            .unwrap()
            .name,
        "clock_gettime"
    );
    assert_eq!(lookup_syscall_x86_64(228).unwrap().name, "clock_gettime");

    let mut env = TestKernelEnv::new_stub();
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap timespec page");
    // Pre-fault the page and clear R2 dirty set so we prove clock_gettime marks it dirty.
    env.mm.write_guest_u64(env.as_handle, buf_va, 0).unwrap();
    let _ = env.pool.drain_dirty();

    // CLOCK_MONOTONIC
    let mono_before = host().monotonic_nanos();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_CLOCK_GETTIME as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [CLOCK_MONOTONIC as u64, buf_va, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    let mono_after = host().monotonic_nanos();
    let dirty_mono = env.pool.drain_dirty();
    assert!(
        !dirty_mono.is_empty(),
        "clock_gettime must mark written guest page dirty in R2"
    );

    let mut raw = [0u8; 16];
    env.mm.copy_in(env.as_handle, buf_va, &mut raw).unwrap();
    let ts_mono = decode_timespec(&raw);
    assert!(ts_mono.is_valid());
    let mono_got = (ts_mono.tv_sec as u64) * (NANOS_PER_SEC as u64) + (ts_mono.tv_nsec as u64);
    assert!(
        mono_got >= mono_before && mono_got <= mono_after,
        "monotonic time {mono_got} outside [{mono_before}, {mono_after}]"
    );

    // CLOCK_REALTIME
    let real_before = host().realtime_nanos();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_CLOCK_GETTIME as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [CLOCK_REALTIME as u64, buf_va, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    let real_after = host().realtime_nanos();
    assert!(!env.pool.drain_dirty().is_empty());

    env.mm.copy_in(env.as_handle, buf_va, &mut raw).unwrap();
    let ts_real = decode_timespec(&raw);
    assert!(ts_real.is_valid());
    let real_got = (ts_real.tv_sec as u64) * (NANOS_PER_SEC as u64) + (ts_real.tv_nsec as u64);
    assert!(
        real_got >= real_before && real_got <= real_after,
        "realtime {real_got} outside [{real_before}, {real_after}]"
    );

    // Unknown clock IDs (`MAX_CLOCKS`, 99, a CPU-clock id with the fd-clock
    // encoding) return -EINVAL; unmapped pointer returns -EFAULT.
    {
        let mut ctx = env.make_ctx();
        for bad_clock in [16, 99, u64::MAX] {
            assert_eq!(
                dispatch_syscall_arm64(
                    syscall::SYS_CLOCK_GETTIME as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [bad_clock, buf_va, 0, 0, 0, 0]
                    }
                ),
                SyscallOutcome::Error(Errno::EINVAL)
            );
        }
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_CLOCK_GETTIME as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [CLOCK_MONOTONIC as u64, 0x1000, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }

    env.teardown();
}

#[test]
fn r7d_nanosleep_uses_interruptible_wait_and_handles_signal_and_stop() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_NANOSLEEP as usize)
            .unwrap()
            .name,
        "nanosleep"
    );
    assert_eq!(lookup_syscall_x86_64(35).unwrap().name, "nanosleep");

    let mut env = TestKernelEnv::new_stub();
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap nanosleep buffer");
    let req_va = buf_va;
    let rem_va = buf_va + 64;

    // 1. Validation: reject negative tv_sec, negative tv_nsec, tv_nsec >= 1e9, and bad pointer.
    for invalid in [
        Timespec {
            tv_sec: -1,
            tv_nsec: 0,
        },
        Timespec {
            tv_sec: 0,
            tv_nsec: -5,
        },
        Timespec {
            tv_sec: 0,
            tv_nsec: NANOS_PER_SEC,
        },
        Timespec {
            tv_sec: 1,
            tv_nsec: NANOS_PER_SEC + 1,
        },
    ] {
        env.mm
            .copy_out(env.as_handle, req_va, &encode_timespec(invalid))
            .unwrap();
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_NANOSLEEP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [req_va, rem_va, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
    }
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_NANOSLEEP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0x1000, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }

    // 2. Short sleep completes cleanly returning 0.
    let short_ts = Timespec {
        tv_sec: 0,
        tv_nsec: 5_000_000, // 5 ms
    };
    env.mm
        .copy_out(env.as_handle, req_va, &encode_timespec(short_ts))
        .unwrap();
    let before = host().monotonic_nanos();
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_NANOSLEEP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [req_va, rem_va, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    let elapsed = host().monotonic_nanos().saturating_sub(before);
    assert!(
        elapsed >= 4_000_000,
        "5 ms nanosleep returned too early ({elapsed} ns)"
    );
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());

    // 3. Interrupted by a deliverable signal: writes remaining time to `rem` (marking R2 dirty)
    //    and returns RestartKind::RestartBlock.
    let long_ts = Timespec {
        tv_sec: 0,
        tv_nsec: 400_000_000, // 400 ms
    };
    env.mm
        .copy_out(env.as_handle, req_va, &encode_timespec(long_ts))
        .unwrap();
    env.mm.copy_out(env.as_handle, rem_va, &[0u8; 16]).unwrap();
    let _ = env.pool.drain_dirty();

    let tasks_sig = Arc::clone(&env.tasks);
    let quiescence_sig = Arc::clone(&env.quiescence);
    let task_h = env.task;
    let sig_thread = thread::spawn(move || {
        let t = quiescence_sig.register();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !tasks_sig.waiters().is_in_interruptible_wait(task_h) {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        tasks_sig
            .queue_task_signal(task_h, SIGUSR1, SigInfo::default(), &t)
            .expect("queue SIGUSR1 to sleeping task");
    });

    let sig_outcome = {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_NANOSLEEP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [req_va, rem_va, 0, 0, 0, 0],
            },
        )
    };
    sig_thread.join().expect("signal sender join");

    assert_eq!(
        sig_outcome,
        SyscallOutcome::Restart(RestartKind::RestartBlock)
    );
    assert!(
        !env.pool.drain_dirty().is_empty(),
        "writing `rem` on signal interrupt must mark guest page dirty in R2"
    );
    let mut rem_bytes = [0u8; 16];
    env.mm
        .copy_in(env.as_handle, rem_va, &mut rem_bytes)
        .unwrap();
    let rem_ts = decode_timespec(&rem_bytes);
    assert!(rem_ts.is_valid());
    let rem_nanos = (rem_ts.tv_sec as u64) * (NANOS_PER_SEC as u64) + (rem_ts.tv_nsec as u64);
    assert!(
        rem_nanos > 0 && rem_nanos <= 400_000_000,
        "remaining time {rem_nanos} ns must lie in (0, 400ms]"
    );

    // Drain the queued SIGUSR1 and clear RestartRecord before testing stop-the-world.
    let _ = env
        .tasks
        .dequeue_deliverable_signal(env.owner_ref(), &env.thread);
    env.tasks
        .restart_record_mut(env.owner.as_mut().unwrap())
        .clear();

    // 4. Interrupted by stop-the-world: unwinds with RestartKind::StopTheWorld, preserves exact
    //    absolute deadline in RestartRecord, leaves `rem` untouched, and resumes cleanly without
    //    re-reading `req`!
    let stw_ts = Timespec {
        tv_sec: 0,
        tv_nsec: 60_000_000, // 60 ms
    };
    env.mm
        .copy_out(env.as_handle, req_va, &encode_timespec(stw_ts))
        .unwrap();
    let rem_sentinel = [0x5Au8; 16];
    env.mm
        .copy_out(env.as_handle, rem_va, &rem_sentinel)
        .unwrap();

    let tasks_stw = Arc::clone(&env.tasks);
    let stw_thread = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !tasks_stw.waiters().is_in_interruptible_wait(task_h) {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        tasks_stw.request_stop_all();
    });

    let stw_outcome = {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_NANOSLEEP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [req_va, rem_va, 0, 0, 0, 0],
            },
        )
    };
    stw_thread.join().expect("stw sender join");

    assert_eq!(
        stw_outcome,
        SyscallOutcome::Restart(RestartKind::StopTheWorld)
    );
    let rec = *env.tasks.restart_record(env.owner_ref());
    assert!(rec.is_active());
    assert!(rec.bypass_seccomp());
    let saved_deadline = rec.deadline().expect("absolute expiry preserved");
    assert_eq!(saved_deadline.clock, ClockId::Monotonic);

    // `rem` must NOT be modified on a transparent stop-the-world pause.
    env.mm
        .copy_in(env.as_handle, rem_va, &mut rem_bytes)
        .unwrap();
    assert_eq!(rem_bytes, rem_sentinel);

    // Clear stop request, corrupt `req_va` with negative Timespec, and resume nanosleep:
    // it MUST reuse `saved_deadline` without re-reading `req_va` and complete returning 0!
    env.tasks.unpark_all();
    env.mm
        .copy_out(
            env.as_handle,
            req_va,
            &encode_timespec(Timespec {
                tv_sec: -42,
                tv_nsec: -1,
            }),
        )
        .unwrap();
    let resume_outcome = {
        let mut ctx = env.make_ctx();
        dispatch_syscall_arm64(
            syscall::SYS_NANOSLEEP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [req_va, rem_va, 0, 0, 0, 0],
            },
        )
    };
    assert_eq!(resume_outcome, SyscallOutcome::Return(0));
    assert!(saved_deadline.is_expired());
    assert!(!env.tasks.restart_record(env.owner_ref()).is_active());

    env.teardown();
}

#[test]
fn r7d_sysinfo_times_and_gettimeofday_reflect_clock_rebase() {
    let mut env = TestKernelEnv::new_stub();
    let buf_va = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap buffer page");

    let read_sysinfo_uptime = |env: &mut TestKernelEnv<_>| -> u64 {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_SYSINFO as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [buf_va, 0, 0, 0, 0, 0],
                },
            ),
            SyscallOutcome::Return(0)
        );
        let mut bytes = [0u8; 8];
        env.mm.copy_in(env.as_handle, buf_va, &mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    };

    let read_times_ticks = |env: &mut TestKernelEnv<_>| -> u64 {
        let mut ctx = env.make_ctx();
        match dispatch_syscall_arm64(
            syscall::SYS_TIMES as usize,
            &mut ctx,
            &SyscallArgs {
                args: [0, 0, 0, 0, 0, 0],
            },
        ) {
            SyscallOutcome::Return(ticks) => ticks,
            other => panic!("unexpected times outcome: {other:?}"),
        }
    };

    let read_gettimeofday_secs = |env: &mut TestKernelEnv<_>| -> i64 {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_GETTIMEOFDAY as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [buf_va, 0, 0, 0, 0, 0],
                },
            ),
            SyscallOutcome::Return(0)
        );
        let mut bytes = [0u8; 8];
        env.mm.copy_in(env.as_handle, buf_va, &mut bytes).unwrap();
        i64::from_le_bytes(bytes)
    };

    let uptime_before = read_sysinfo_uptime(&mut env);
    let ticks_before = read_times_ticks(&mut env);
    let tod_before = read_gettimeofday_secs(&mut env);

    // Apply synthetic restore offsets: +500s monotonic, +900s boottime, +1200s realtime.
    env.tasks
        .clock_rebase()
        .set_offsets(rvisor_kernel_task::ClockOffsets {
            monotonic_offset_ns: 500_000_000_000,
            boottime_offset_ns: 900_000_000_000,
            realtime_offset_ns: 1_200_000_000_000,
        });

    let uptime_after = read_sysinfo_uptime(&mut env);
    let ticks_after = read_times_ticks(&mut env);
    let tod_after = read_gettimeofday_secs(&mut env);

    assert!(
        uptime_after >= uptime_before + 899 && uptime_after <= uptime_before + 905,
        "sysinfo uptime must reflect rebased CLOCK_BOOTTIME: {uptime_before} -> {uptime_after}"
    );
    // USER_HZ = 100 ticks/sec, so +500s monotonic => +50_000 ticks.
    assert!(
        ticks_after >= ticks_before + 49_900 && ticks_after <= ticks_before + 50_500,
        "times(2) must reflect rebased CLOCK_MONOTONIC: {ticks_before} -> {ticks_after}"
    );
    assert!(
        tod_after >= tod_before + 1_199 && tod_after <= tod_before + 1_205,
        "gettimeofday(2) must reflect rebased CLOCK_REALTIME: {tod_before} -> {tod_after}"
    );

    env.teardown();
}
