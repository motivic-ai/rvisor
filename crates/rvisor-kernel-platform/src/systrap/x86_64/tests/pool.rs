//! Pre-booted stub pool unit tests for Linux x86-64 `systrap`.

use core::ffi::c_int;
use core::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, MapSource, Platform, PlatformError, Prot, VcpuConfig,
};

use super::super::super::SeccompTrapConfig;
use super::super::super::common::{poll_in, try_pidfd_open};
use super::super::platform::SeccompTrapPlatform;
use super::super::stub::MAX_DYING_STUBS;
use super::{
    TestChildGuard, assert_pid_fully_reaped, max_backoff_attempts, wait_child_bounded,
    wait_for_pool_ready,
};
use crate::host::{BackingRegistry, OwnedFd};

#[test]
fn stub_pool_no_leak_on_drop_right_after_creation_and_during_refill() {
    const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_LEAK_HELPER";
    const PR_SET_CHILD_SUBREAPER: c_int = 36;
    unsafe extern "C" {
        fn prctl(option: c_int, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> c_int;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    }

    if std::env::var_os(HELPER_ENV).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "systrap::x86_64::tests::pool::stub_pool_no_leak_on_drop_right_after_creation_and_during_refill",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn subreaper helper");
        let mut guard = TestChildGuard(Some(child));
        let status = wait_child_bounded(&mut guard, Duration::from_secs(30));
        assert!(status.success(), "pool leak helper failed: {status}");
        return;
    }

    fn count_self_fds() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .filter_map(Result::ok)
            .count()
    }

    fn count_self_tasks() -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("read /proc/self/task")
            .filter_map(Result::ok)
            .count()
    }

    fn wait_for_task_count(expected: usize, timeout: Duration) -> usize {
        let start = std::time::Instant::now();
        loop {
            let count = count_self_tasks();
            if count == expected || start.elapsed() >= timeout {
                return count;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes integer arguments.
    let rc = unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    assert_eq!(rc, 0, "PR_SET_CHILD_SUBREAPER failed");

    // Warm up process-global singletons (sealed code memfd, raw spawner) before baseline.
    drop(
        SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(0))
            .expect("warmup platform"),
    );
    let fds_before = count_self_fds();
    let tasks_before = count_self_tasks();

    // 1. Drop immediately after creation.
    for _ in 0..16 {
        let plat =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(2))
                .expect("platform");
        drop(plat);
    }

    // 2. Drop while a refill spawn is actively in flight (or has just populated).
    for _ in 0..16 {
        let plat =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(4))
                .expect("platform");
        let pool = plat.stub_pool.as_ref().expect("pool enabled");
        let start = std::time::Instant::now();
        loop {
            let st = pool.shared.lock();
            if st.in_flight || !st.ready.is_empty() {
                break;
            }
            drop(st);
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "refill thread never started spawning within 5s"
            );
            if start.elapsed() < Duration::from_millis(10) {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(plat);
    }

    // 3. Drop after full pool, takes, and partial destroys.
    {
        let plat =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(3))
                .expect("platform");
        wait_for_pool_ready(&plat, 3, Duration::from_secs(5));
        // Wait for any already-joined refill thread from step 2 to unlink from /proc/self/task.
        let tasks_during = wait_for_task_count(tasks_before + 1, Duration::from_secs(5));
        assert_eq!(
            tasks_during,
            tasks_before + 1,
            "expected one refill thread while pool is alive: before={tasks_before}, during={tasks_during}"
        );
        let s1 = plat.new_address_space().expect("s1");
        let s2 = plat.new_address_space().expect("s2");
        let _s3 = plat.new_address_space().expect("s3");
        let _s4 = plat.new_address_space().expect("s4");
        plat.destroy_address_space(s1).expect("destroy s1");
        plat.destroy_address_space(s2).expect("destroy s2");
        drop(plat);
    }

    let mut status: c_int = 0;
    // SAFETY: `waitpid(-1, &mut status, WNOHANG)` checks for any remaining child process.
    let wrc = unsafe {
        waitpid(-1, &raw mut status, 1 /* WNOHANG */)
    };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    assert!(
        wrc == -1 && err == Errno::ECHILD.raw(),
        "leaked child/zombie after pool drops: waitpid(-1)={wrc}, errno={err}"
    );
    let fds_after = count_self_fds();
    assert_eq!(
        fds_after, fds_before,
        "fd leak after pool drops: before={fds_before}, after={fds_after}"
    );
    // pthread_join wakes on clear_child_tid before the kernel unlinks the task from /proc/self/task.
    let tasks_after = wait_for_task_count(tasks_before, Duration::from_secs(5));
    assert_eq!(
        tasks_after, tasks_before,
        "thread leak after pool drops: before={tasks_before}, after={tasks_after}"
    );
}

#[test]
fn stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_LIFELINE_NS";

    if let Ok(ns_str) = std::env::var(HELPER_ENV) {
        let lifeline_ns: u64 = ns_str.parse().expect("parse lifeline_ns");
        let plat = SeccompTrapPlatform::with_config(
            SeccompTrapConfig::default()
                .with_stub_pool_size(2)
                .with_handover_lifeline_ns(lifeline_ns),
        )
        .expect("helper platform");
        wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
        let pids = plat.debug_pooled_stub_pids();
        assert_eq!(pids.len(), 2);
        println!("{} {}", pids[0], pids[1]);
        std::io::stdout().flush().expect("flush");
        // Keep platform alive until parent sends SIGKILL; bounded to prevent orphans.
        std::thread::sleep(Duration::from_secs(30));
        return;
    }

    for lifeline_ns in [0u64, 50_000_000u64] {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, lifeline_ns.to_string())
            .args([
                "--exact",
                "systrap::x86_64::tests::pool::stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill",
                "--nocapture",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn lifeline helper");
        let mut guard = TestChildGuard(Some(child));
        let stdout = guard
            .0
            .as_mut()
            .expect("child")
            .stdout
            .take()
            .expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let parts: Vec<i32> = line
                    .split_whitespace()
                    .filter_map(|t| t.parse().ok())
                    .collect();
                if parts.len() == 2 {
                    let _ = tx.send(parts);
                    return;
                }
                line.clear();
            }
        });
        let pids = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out reading pooled stub pids from helper");

        let pidfds: Vec<OwnedFd> = pids
            .iter()
            .map(|&p| try_pidfd_open(p).expect("pidfd_open pooled stub"))
            .collect();
        for (&pid, pidfd) in pids.iter().zip(&pidfds) {
            assert!(
                !poll_in(pidfd.as_raw_fd(), 0),
                "pooled stub {pid} (lifeline_ns={lifeline_ns}) exited before warden SIGKILL"
            );
        }

        // SIGKILL the helper warden and reap it; unused pooled stubs must die via lifeline.
        let mut child = guard.0.take().expect("child");
        child.kill().expect("SIGKILL helper warden");
        let _ = child.wait();
        let _ = reader.join();

        for (&pid, pidfd) in pids.iter().zip(&pidfds) {
            assert!(
                poll_in(pidfd.as_raw_fd(), 5_000_000_000),
                "pooled stub {pid} (lifeline_ns={lifeline_ns}) survived warden SIGKILL"
            );
        }
    }
}

#[test]
fn stub_pool_is_bounded_and_never_runs_ahead_of_target() {
    // Target 0: no pool, no refill thread, inline spawn works.
    let plat0 =
        SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(0))
            .expect("plat0");
    assert!(plat0.stub_pool.is_none());
    assert!(plat0.debug_pooled_stub_pids().is_empty());
    let s0 = plat0.new_address_space().expect("s0");
    let p0 = plat0.stub_pid(s0).expect("p0");
    plat0.destroy_address_space(s0).expect("destroy s0");
    drop(plat0);
    assert_pid_fully_reaped(p0);

    // Cap at MAX_STUB_POOL_SIZE even if struct field is set directly past the cap.
    let over = SeccompTrapConfig {
        stub_pool_size: 20,
        ..SeccompTrapConfig::default()
    };
    let plat_cap = SeccompTrapPlatform::with_config(over).expect("plat_cap");
    assert_eq!(
        plat_cap.config().stub_pool_size,
        SeccompTrapConfig::MAX_STUB_POOL_SIZE
    );
    assert_eq!(
        plat_cap.stub_pool.as_ref().expect("pool").shared.target,
        SeccompTrapConfig::MAX_STUB_POOL_SIZE
    );
    drop(plat_cap);

    // Target 2: stops at target, sleeps without extra attempts, and stays bounded.
    const TARGET: usize = 2;
    let plat =
        SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(TARGET))
            .expect("plat");
    wait_for_pool_ready(&plat, TARGET, Duration::from_secs(5));
    let pool = plat.stub_pool.as_ref().expect("pool");
    let attempts_at_full = {
        let st = pool.shared.lock();
        assert_eq!(st.ready.len(), TARGET);
        assert!(!st.in_flight);
        st.refill_attempts
    };
    std::thread::sleep(Duration::from_millis(60));
    {
        let st = pool.shared.lock();
        assert_eq!(st.ready.len(), TARGET);
        assert!(!st.in_flight);
        assert_eq!(
            st.refill_attempts, attempts_at_full,
            "refill thread ran ahead of target while pool was full"
        );
    }

    let count_live_spaces = || -> usize {
        plat.spaces
            .shards
            .iter()
            .map(|s| {
                s.0.read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
            })
            .sum()
    };

    let mut all_pids = plat.debug_pooled_stub_pids();
    for _ in 0..24 {
        let space = plat.new_address_space().expect("new_address_space");
        all_pids.push(plat.stub_pid(space).expect("stub_pid"));
        let live = count_live_spaces();
        assert_eq!(live, 1, "expected 1 live space after create");
        let (ready, in_flight) = {
            let st = pool.shared.lock();
            (st.ready.len(), usize::from(st.in_flight))
        };
        let dying = plat.dying.len();
        assert!(
            ready + in_flight <= TARGET,
            "ready+in_flight={} > target={TARGET}",
            ready + in_flight
        );
        assert!(dying <= MAX_DYING_STUBS);
        assert!(
            live + ready + in_flight + dying <= 1 + TARGET + MAX_DYING_STUBS,
            "total tracked stubs {} exceeded bound",
            live + ready + in_flight + dying
        );

        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        let live = count_live_spaces();
        assert_eq!(live, 0, "expected 0 live spaces after destroy");
        let (ready, in_flight) = {
            let st = pool.shared.lock();
            (st.ready.len(), usize::from(st.in_flight))
        };
        let dying = plat.dying.len();
        assert!(ready + in_flight <= TARGET);
        assert!(dying <= MAX_DYING_STUBS);
        assert!(
            live + ready + in_flight + dying <= TARGET + MAX_DYING_STUBS,
            "total tracked stubs {} exceeded bound",
            live + ready + in_flight + dying
        );
    }
    all_pids.extend(plat.debug_pooled_stub_pids());
    drop(plat);
    all_pids.sort_unstable();
    all_pids.dedup();
    for pid in all_pids {
        assert_pid_fully_reaped(pid);
    }
}

#[test]
fn stub_pool_refill_failure_backs_off_and_inline_fallback_works() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::Host;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&registry),
        SeccompTrapConfig::default().with_stub_pool_size(2),
    )
    .expect("plat");
    let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("backing");
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
    }

    wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
    let pool = plat.stub_pool.as_ref().expect("pool");
    {
        let mut st = pool.shared.lock();
        st.fail_next_spawns = 100;
    }

    // Drain both ready stubs so refill attempts fail.
    let s1 = plat.new_address_space().expect("s1");
    let s2 = plat.new_address_space().expect("s2");
    let mut pids = vec![
        plat.stub_pid(s1).expect("p1"),
        plat.stub_pid(s2).expect("p2"),
    ];

    // Wait for the refill thread to observe failure and enter backoff.
    let start = std::time::Instant::now();
    let attempts_after_fail = loop {
        let st = pool.shared.lock();
        if st.last_failed {
            break st.refill_attempts;
        }
        drop(st);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "refill thread never recorded injected failure"
        );
        std::thread::sleep(Duration::from_millis(1));
    };

    // Must back off rather than spin while failing.
    let sleep_start = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(180));
    let attempts_after_sleep = pool.shared.lock().refill_attempts;
    let elapsed = sleep_start.elapsed();
    let max_allowed = max_backoff_attempts(elapsed);
    assert!(
        attempts_after_sleep - attempts_after_fail <= max_allowed,
        "refill thread spun during failure: {} extra attempts in {elapsed:?} (max {max_allowed})",
        attempts_after_sleep - attempts_after_fail
    );

    // Inline spawn still works while refill is failing.
    let s3 = plat.new_address_space().expect("inline s3");
    pids.push(plat.stub_pid(s3).expect("p3"));
    plat.map(
        s3,
        GuestRange::new(0x0040_0000, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map s3");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
    assert_eq!(plat.run(vcpu, s3, &mut regs), Ok(Exit::Syscall));
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");

    // Clear fault injection; the next take wakes refill immediately and fills the pool.
    pool.shared.lock().fail_next_spawns = 0;
    let s4 = plat.new_address_space().expect("s4 triggers retry");
    pids.push(plat.stub_pid(s4).expect("p4"));
    wait_for_pool_ready(&plat, 2, Duration::from_secs(5));

    let hits_before = pool.shared.lock().take_hits;
    let s5 = plat.new_address_space().expect("s5 from recovered pool");
    pids.push(plat.stub_pid(s5).expect("p5"));
    assert_eq!(pool.shared.lock().take_hits, hits_before + 1);

    for s in [s1, s2, s3, s4, s5] {
        plat.destroy_address_space(s).expect("destroy");
    }
    pids.extend(plat.debug_pooled_stub_pids());
    drop(plat);
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        assert_pid_fully_reaped(pid);
    }
    host.release_region(code_reg.id).expect("release");
}

#[test]
fn stub_pool_real_emfile_failure_propagates_inline_error_and_recovers() {
    const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_EMFILE_HELPER";
    const RLIMIT_NOFILE: c_int = 7;

    #[repr(C)]
    struct Rlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    unsafe extern "C" {
        fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
        fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
    }

    if std::env::var_os(HELPER_ENV).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "systrap::x86_64::tests::pool::stub_pool_real_emfile_failure_propagates_inline_error_and_recovers",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn emfile helper");
        let mut guard = TestChildGuard(Some(child));
        let status = wait_child_bounded(&mut guard, Duration::from_secs(30));
        assert!(status.success(), "emfile helper failed: {status}");
        return;
    }

    let plat =
        SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(1))
            .expect("plat");
    wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
    let pool = plat.stub_pool.as_ref().expect("pool");

    // Tighten soft RLIMIT_NOFILE (per-process only) and fill up to 2 FDs short of the limit.
    let mut rlim = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `rlim` is a valid out-pointer to `Rlimit`.
    assert_eq!(unsafe { getrlimit(RLIMIT_NOFILE, &raw mut rlim) }, 0);
    let cur_open = std::fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .count() as u64;
    let new_soft = (cur_open + 32).min(rlim.rlim_cur);
    let tight = Rlimit {
        rlim_cur: new_soft,
        rlim_max: rlim.rlim_max,
    };
    // SAFETY: `tight` lowers only the soft limit within `rlim_max`.
    assert_eq!(unsafe { setrlimit(RLIMIT_NOFILE, &raw const tight) }, 0);

    let mut fillers = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        fillers.push(f);
    }
    // Leave 2 FDs free (not enough for the 5+ FDs `StubProcess::spawn` needs).
    fillers.pop();
    fillers.pop();

    // Taking the already-booted pooled stub succeeds even at EMFILE.
    let s1 = plat.new_address_space().expect("pooled s1 under EMFILE");
    let pid1 = plat.stub_pid(s1).expect("pid1");

    // Second space misses the empty pool and propagates the inline EMFILE error.
    let err = plat
        .new_address_space()
        .expect_err("inline spawn must fail with EMFILE");
    assert_eq!(err, PlatformError::Backend(Errno::EMFILE.raw()));

    // Wait for refill to fail and confirm it backs off without spinning.
    let start = std::time::Instant::now();
    let attempts_after_fail = loop {
        let st = pool.shared.lock();
        if st.last_failed {
            break st.refill_attempts;
        }
        drop(st);
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    };
    let sleep_start = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(150));
    let attempts_after_sleep = pool.shared.lock().refill_attempts;
    let elapsed = sleep_start.elapsed();
    let max_allowed = max_backoff_attempts(elapsed);
    assert!(
        attempts_after_sleep - attempts_after_fail <= max_allowed,
        "refill thread spun under EMFILE: {} attempts in {elapsed:?} (max {max_allowed})",
        attempts_after_sleep - attempts_after_fail
    );

    // Restore FD headroom; inline spawn works again and wakes the refill thread to recover.
    drop(fillers);
    // SAFETY: restoring original `rlim` read from `getrlimit`.
    let _ = unsafe { setrlimit(RLIMIT_NOFILE, &raw const rlim) };

    let s2 = plat.new_address_space().expect("s2 after EMFILE recovery");
    let pid2 = plat.stub_pid(s2).expect("pid2");
    wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
    let pooled_pid = plat.debug_pooled_stub_pids()[0];

    plat.destroy_address_space(s1).expect("destroy s1");
    plat.destroy_address_space(s2).expect("destroy s2");
    drop(plat);
    assert_pid_fully_reaped(pid1);
    assert_pid_fully_reaped(pid2);
    assert_pid_fully_reaped(pooled_pid);
}

#[test]
fn stub_pool_taken_space_supports_live_handover_and_pooled_stubs_are_not_exported() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::Host;

    const LIFELINE_NS: u64 = 100_000_000;
    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default()
            .with_handover_lifeline_ns(LIFELINE_NS)
            .with_stub_pool_size(2),
    )
    .expect("plat_blue");

    wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(5));
    let initial_pooled = plat_blue.debug_pooled_stub_pids();

    let space_blue = plat_blue.new_address_space().expect("space_blue");
    let handed_pid = plat_blue.stub_pid(space_blue).expect("handed_pid");
    assert!(
        initial_pooled.contains(&handed_pid),
        "expected space_blue pid {handed_pid} to come from pool {initial_pooled:?}"
    );
    wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(5));
    let unused_blue_pooled = plat_blue.debug_pooled_stub_pids();
    assert!(!unused_blue_pooled.contains(&handed_pid));

    let code_reg = host_blue.alloc_backing(PAGE_SIZE as usize).expect("code");
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
    }
    plat_blue
        .map(
            space_blue,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map");
    let vcpu_blue = plat_blue.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );

    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export.stub_pid, handed_pid);

    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::new(BackingRegistry::new()),
        SeccompTrapConfig::default()
            .with_handover_lifeline_ns(LIFELINE_NS)
            .with_stub_pool_size(2),
    )
    .expect("plat_green");
    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate");
    let handed_pidfd = try_pidfd_open(handed_pid).expect("pidfd_open handed stub");

    // Dropping Blue reaps its unused pooled stubs without harming the handed-off stub.
    drop(plat_blue);
    for pid in unused_blue_pooled {
        assert_pid_fully_reaped(pid);
    }
    assert!(
        !poll_in(handed_pidfd.as_raw_fd(), 0),
        "handed-off stub died when Blue dropped"
    );

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig::default())
        .expect("vcpu_green");
    let mut regs_green = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs_green),
        Ok(Exit::Syscall)
    );

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
    let green_pooled = plat_green.debug_pooled_stub_pids();
    drop(plat_green);
    assert!(
        poll_in(handed_pidfd.as_raw_fd(), 5_000_000_000),
        "handed-off stub did not exit after Green dropped"
    );
    for pid in green_pooled {
        assert_pid_fully_reaped(pid);
    }
    host_blue.release_region(code_reg.id).expect("release");
}

#[test]
fn stub_pool_concurrent_multithreaded_create_run_destroy() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::Host;

    const THREADS: usize = 4;
    const ITERS_PER_THREAD: usize = 16;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default().with_stub_pool_size(2),
        )
        .expect("plat"),
    );
    let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("backing");
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
    }

    wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
    let barrier = Arc::new(std::sync::Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let plat = Arc::clone(&plat);
        let barrier = Arc::clone(&barrier);
        let region = code_reg.id;
        handles.push(std::thread::spawn(move || {
            let mut pids = Vec::with_capacity(ITERS_PER_THREAD);
            barrier.wait();
            for _ in 0..ITERS_PER_THREAD {
                let space = plat.new_address_space().expect("new_address_space");
                pids.push(plat.stub_pid(space).expect("stub_pid"));
                plat.map(
                    space,
                    GuestRange::new(0x0040_0000, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map");
                let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
                assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
                plat.destroy_address_space(space)
                    .expect("destroy_address_space");
            }
            pids
        }));
    }

    let mut all_pids = Vec::new();
    for h in handles {
        all_pids.extend(h.join().expect("worker thread"));
    }
    assert_eq!(
        plat.destroy_fast_count.load(Ordering::Relaxed),
        (THREADS * ITERS_PER_THREAD) as u64
    );
    all_pids.extend(plat.debug_pooled_stub_pids());
    drop(plat);
    all_pids.sort_unstable();
    all_pids.dedup();
    for pid in all_pids {
        assert_pid_fully_reaped(pid);
    }
    host.release_region(code_reg.id).expect("release");
}
