use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
use rvisor_kernel_core::{
    CacheMode, DeviceRange, Exit, GuestRange, Host, MapSource, Platform, PlatformError, Prot,
    RegionId, SpaceId, VcpuConfig,
};
use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};
use std::fs::{self, File, OpenOptions};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::helpers::*;

fn stub_fds(pid: i32) -> usize {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub /proc/fd")
        .count()
}

/// The stub keeps backing fds across `map` calls (64-entry fd cache). A released backing is
/// never served again, even when the warden reuses its fd number; a released region cannot
/// be mapped from the cache; with more live backings than cache entries every map still gets
/// its own backing; and the stub's fd table stays bounded and drops released backings.
#[test]
fn systrap_arm64_map_fd_cache_is_never_stale_and_bounded() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    let load = |va: u64| run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [va, 0]);
    let page = |value: u64| {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &value.to_le_bytes());
        p
    };
    let map = |va: u64, region: RegionId| {
        map_backing(plat.as_ref(), space, va, region, 0, PAGE_SIZE, Prot::READ)
    };
    let va = 0x0100_0000u64;

    // Map, hit, unmap, release: the next backing (often on the same host fd) is never stale.
    for round in 0..100u64 {
        let p = page(0x5eed_0000 + round);
        for _ in 0..2 {
            map(va, p.id).expect("map");
            assert_eq!(
                load(va),
                (Ok(Exit::Syscall), 0x5eed_0000 + round),
                "round {round}"
            );
        }
        plat.unmap(space, GuestRange::new(va, PAGE_SIZE))
            .expect("unmap");
        host.release_region(p.id).expect("release");
    }
    assert!(
        stub_fds(pid) <= 4,
        "dead cache fds stay open: {}",
        stub_fds(pid)
    );

    // Released while still mapped: the guest keeps its pages, but the region cannot be
    // mapped again, and the next backing at the same address is its own.
    let p = page(0xdead);
    map(va, p.id).expect("map");
    host.release_region(p.id).expect("release");
    assert!(map(va + PAGE_SIZE, p.id).is_err(), "released region mapped");
    assert!(
        matches!(load(va + PAGE_SIZE).0, Ok(Exit::Fault { addr, .. }) if addr == va + PAGE_SIZE),
        "nothing may be mapped from a released region"
    );
    assert_eq!(load(va), (Ok(Exit::Syscall), 0xdead));
    let q = page(0xbeef);
    map(va, q.id).expect("map q");
    assert_eq!(load(va), (Ok(Exit::Syscall), 0xbeef));

    // More live backings than cache entries: eviction never mixes them up.
    let pages: Vec<_> = (0..80u64).map(|i| page(0xc000 + i)).collect();
    for round in 0..2 {
        for (i, p) in pages.iter().enumerate() {
            let at = 0x0200_0000 + i as u64 * 0x1_0000;
            map(at, p.id).expect("map");
            assert_eq!(
                load(at),
                (Ok(Exit::Syscall), 0xc000 + i as u64),
                "round {round} page {i}"
            );
        }
        assert!(
            stub_fds(pid) <= 2 + 64,
            "fd cache unbounded: {}",
            stub_fds(pid)
        );
    }
    for p in &pages {
        host.release_region(p.id).expect("release");
    }
    host.release_region(q.id).expect("release q");
    let r = page(0x1234);
    map(va, r.id).expect("map r");
    assert_eq!(load(va), (Ok(Exit::Syscall), 0x1234));
    assert!(
        stub_fds(pid) <= 4,
        "released backings still pinned: {}",
        stub_fds(pid)
    );
    plat.destroy_address_space(space).expect("destroy");
    host.release_region(r.id).expect("release r");
}

unsafe extern "C" {
    fn prlimit(
        pid: core::ffi::c_int,
        resource: core::ffi::c_int,
        new_limit: *const [u64; 2],
        old_limit: *mut [u64; 2],
    ) -> core::ffi::c_int;
}

/// Set the soft limit only (raising a hard limit needs `CAP_SYS_RESOURCE`).
fn set_stub_rlimit(pid: i32, resource: i32, cur: u64) {
    let mut old = [0u64; 2];
    // SAFETY: `old` is a valid writable `struct rlimit`; no new value is passed.
    let rc = unsafe { prlimit(pid, resource, std::ptr::null(), &mut old) };
    assert_eq!(rc, 0, "prlimit({pid}, {resource}) get");
    let lim = [cur.min(old[1]), old[1]];
    // SAFETY: `lim` is a valid `struct rlimit`; no old value is requested.
    let rc = unsafe { prlimit(pid, resource, &lim, std::ptr::null_mut()) };
    assert_eq!(rc, 0, "prlimit({pid}, {resource}, {cur})");
}

fn stub_fd_numbers(pid: i32) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub /proc/fd")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Review m1 of #485: a cache install whose `dup3` succeeds but whose `mmap` fails (here
/// the stub's `RLIMIT_AS` is its current size) must not leave the backing at a cache fd the
/// warden records as free.
#[test]
fn systrap_arm64_failed_cache_install_leaves_no_untracked_fd() {
    let _fds = fd_shared();
    const RLIMIT_AS: i32 = 9;
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    let before = stub_fd_numbers(pid);
    let status = fs::read_to_string(format!("/proc/{pid}/status")).expect("status");
    let vm_kib: u64 = status_field(&status, "VmSize:")
        .split_whitespace()
        .next()
        .and_then(|v| v.parse().ok())
        .expect("VmSize");

    let a = host.alloc_backing(PAGE_SIZE as usize).expect("a");
    set_stub_rlimit(pid, RLIMIT_AS, vm_kib * 1024);
    let res = map_backing(
        plat.as_ref(),
        space,
        0x0100_0000,
        a.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    );
    set_stub_rlimit(pid, RLIMIT_AS, u64::MAX);
    assert!(res.is_err(), "map under RLIMIT_AS = VmSize: {res:?}");
    assert_eq!(
        stub_fd_numbers(pid),
        before,
        "untracked cache fd left in the stub"
    );

    let b = host.alloc_backing(PAGE_SIZE as usize).expect("b");
    write_region_bytes(b.base, 0, &0xbbbbu64.to_le_bytes());
    map_backing(
        plat.as_ref(),
        space,
        0x0100_0000,
        b.id,
        0,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map b");
    assert_eq!(
        run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [0x0100_0000, 0]),
        (Ok(Exit::Syscall), 0xbbbb)
    );
    plat.destroy_address_space(space).expect("destroy");
    host.release_region(a.id).expect("release a");
    host.release_region(b.id).expect("release b");
}

/// Review m2 of #485: with the stub's `RLIMIT_NOFILE` below the cache fds, `dup3` fails;
/// every map must then fall back to the uncached path instead of failing for good.
#[test]
fn systrap_arm64_low_nofile_limit_falls_back_to_uncached_map() {
    let _fds = fd_shared();
    const RLIMIT_NOFILE: i32 = 7;
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let pid = plat.stub_pid(space).expect("pid");
    set_stub_rlimit(pid, RLIMIT_NOFILE, 18);
    let mut pages = Vec::new();
    for i in 0..6u64 {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &(0x100 + i).to_le_bytes());
        let va = 0x0100_0000 + i * 0x1_0000;
        map_backing(plat.as_ref(), space, va, p.id, 0, PAGE_SIZE, Prot::READ)
            .unwrap_or_else(|e| panic!("map {i} with RLIMIT_NOFILE=18: {e:?}"));
        assert_eq!(
            run_at(&plat, vcpu, space, H_CODE + H_OFF_LOAD, [va, 0]),
            (Ok(Exit::Syscall), 0x100 + i)
        );
        pages.push(p);
    }
    plat.destroy_address_space(space).expect("destroy");
    for p in pages {
        host.release_region(p.id).expect("release");
    }
}

/// Review nit of #532: sibling vCPUs keep zeroing `msg_controllen` in the MM thread's
/// `recvmsg` frame (which makes the kernel drop the descriptor) while the warden maps a
/// device. The device descriptor never stays in the stub, every successful map is the device
/// at offset == address, and a failed one leaves nothing at its address.
#[test]
fn systrap_arm64_raced_device_maps_never_leave_the_descriptor_in_the_stub() {
    let _fds = fd_shared();
    use std::os::unix::fs::{FileExt, MetadataExt};
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let pid = plat.stub_pid(space).expect("pid");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let base = 0x1000_0000u64;
    let n = 500u64;
    let dir = temp_dir("raced-device");
    let dev = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.path().join("device"))
        .expect("device file");
    dev.set_len(base + 2 * n * PAGE_SIZE).expect("size device");
    let ino = dev.metadata().expect("metadata").ino();
    let id = plat
        .registry()
        .register_device_for_test(dev.try_clone().expect("dup").into());
    let device_in_stub = || {
        fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("stub fds")
            .filter_map(|e| fs::metadata(e.ok()?.path()).ok())
            .any(|m| m.ino() == ino && m.dev() == dev.metadata().expect("metadata").dev())
    };

    // `msg_controllen` sits at `sp + 40` of the MM thread's 128-byte `recvmsg` frame.
    write_region_bytes(stack_host, 0x800, &0u64.to_le_bytes());
    let sprayers: Vec<_> = (0..3)
        .map(|_| {
            let v = plat.new_vcpu(&VcpuConfig::default()).expect("sprayer");
            let h = start_vcpu(
                &plat,
                v,
                space,
                H_CODE + H_OFF_SPRAY,
                [lay.mm_stack_top - 128 + 40, 0, H_STACK + 0x800],
            );
            (v, h)
        })
        .collect();
    std::thread::sleep(Duration::from_millis(30));

    let (mut ok, mut failed) = (Vec::new(), Vec::new());
    for i in 0..n {
        let va = base + 2 * i * PAGE_SIZE;
        let res = plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: id,
                offset: va,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ.union(Prot::WRITE),
        );
        assert!(
            !device_in_stub(),
            "map {i} ({res:?}) left the device in the stub"
        );
        match res {
            Ok(()) => ok.push(va),
            Err(PlatformError::Backend(e)) if e == Errno::ESRCH.raw() || e == Errno::EIO.raw() => {
                panic!("map {i} killed the stub: {res:?}")
            }
            Err(_) => failed.push(va),
        }
    }
    for (v, h) in sprayers {
        let _ = plat.kick(v);
        assert_eq!(join_within(h, 10, "sprayer"), Ok(Exit::Kicked));
    }
    for &va in &ok {
        dev.write_all_at(&(va ^ 0x5a5a).to_le_bytes(), va)
            .expect("pwrite device");
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]),
            (Ok(Exit::Syscall), va ^ 0x5a5a),
            "Ok map at {va:#x} is not the device at offset == address"
        );
    }
    for &va in &failed {
        assert!(
            matches!(run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]).0, Ok(Exit::Fault { addr, .. }) if addr == va),
            "failed map at {va:#x} left a mapping"
        );
    }
    plat.destroy_address_space(space).expect("destroy");
}

/// `DyingStubs` sweeps killed stubs without blocking on subsequent space creations and
/// destructions, keeps unreaped stubs bounded by `MAX_DYING_STUBS` (8) during a rapid
/// create/destroy storm, never reuses a stub across spaces, and reaps all remaining live
/// and dying stubs synchronously on `SeccompTrapPlatform::drop` with zero zombies.
#[test]
fn systrap_arm64_dying_stubs_sweep_bounded_and_reap_cleanly_on_drop() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("platform");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00d0_0000u64;
    let stack_va = 0x00d1_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

    // 1. Fresh stub after a destroyed space's guest ran, swept on the next space creation.
    let s1 = plat.new_address_space().expect("space 1");
    let pid1 = plat.stub_pid(s1).expect("pid 1");
    map_backing(
        &plat,
        s1,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        s1,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r.pt.x[0] = 42;
    assert_eq!(plat.run(vcpu, s1, &mut r), Ok(Exit::Syscall));
    assert_eq!(r.pt.x[0], 42);
    plat.destroy_address_space(s1).expect("destroy s1");
    assert_pid_reapable_or_gone(pid1);

    let s2 = plat.new_address_space().expect("space 2");
    assert_pid_fully_reaped(pid1);
    let pid2 = plat.stub_pid(s2).expect("pid 2");
    assert_ne!(pid1, pid2);
    plat.destroy_address_space(s2).expect("destroy s2");
    plat.destroy_vcpu(vcpu).expect("destroy vcpu");

    // 2. A 64-space create/destroy storm keeps unreaped stubs bounded by MAX_DYING_STUBS (8),
    //    allowing at most 9 (the 8 held + the one just killed).
    let mut pids = vec![pid2];
    for _ in 0..64 {
        let s = plat.new_address_space().expect("storm space");
        pids.push(plat.stub_pid(s).expect("storm pid"));
        plat.destroy_address_space(s).expect("storm destroy");
        let unreaped = pids.iter().filter(|&&p| is_our_child(p)).count();
        assert!(
            unreaped <= 9,
            "{unreaped} destroyed stubs still unreaped (limit MAX_DYING_STUBS=8)"
        );
    }

    // 3. Create one more live space and drop the platform immediately; every dying and live
    //    stub must be reaped synchronously by `Drop` with zero zombies.
    let live = plat.new_address_space().expect("live space");
    pids.push(plat.stub_pid(live).expect("live pid"));
    drop(plat);

    for pid in pids {
        assert_pid_fully_reaped(pid);
    }
    host.release_region(mem.id).expect("release mem");
}

/// Set in the re-executed test binary that runs the isolated half of
/// `systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks`.
const PIPELINED_SLOT0_CHILD_ENV: &str = "RVISOR_SYSTRAP_ARM64_PIPELINED_SLOT0_CHILD";

/// Slot 0 is spawned while `new_address_space` finishes and adopted only by the first
/// `run()`. Destroying spaces (with and without maps) and dropping the platform before any
/// `run()`, whether slot 0's clone is still in flight or already parked, must leave no vCPU
/// process, zombie or fd behind. Runs in a re-executed copy of this test binary that is a
/// child subreaper, so every orphaned vCPU process is reparented to it and must die there.
#[test]
fn systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks() {
    const NAME: &str =
        "fd_cache_and_slot0::systrap_arm64_pipelined_slot0_destroy_before_run_leaves_zero_leaks";
    if std::env::var_os(PIPELINED_SLOT0_CHILD_ENV).is_some() {
        pipelined_slot0_isolated_child();
        return;
    }
    let _fds = fd_shared();
    let tmp = temp_dir("pipelined-slot0");
    let log_path = tmp.path().join("child.log");
    let log = File::create(&log_path).expect("create child log");
    let mut child = KillOnDrop(
        std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args(["--exact", NAME, "--include-ignored", "--test-threads=1"])
            .args(["--nocapture"])
            .env(PIPELINED_SLOT0_CHILD_ENV, "1")
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().expect("clone log fd"))
            .stderr(log)
            .spawn()
            .expect("re-execute test binary"),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(st) = child.0.try_wait().expect("try_wait isolated child") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "isolated child timed out:\n{}",
            fs::read_to_string(&log_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(status.success(), "isolated child failed ({status}):\n{out}");
    assert!(
        out.contains("1 passed"),
        "isolated child ran no test:\n{out}"
    );
}

/// Every pid that is a child of `parent` per `/proc/<pid>/stat`.
fn children_of(parent: i32) -> Vec<i32> {
    fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let after_comm = stat.rsplit_once(')')?.1.to_owned();
                    after_comm.split_whitespace().nth(1)?.parse::<i32>().ok()
                })
                == Some(parent)
        })
        .collect()
}

/// Reap every child of this (subreaper) process, failing if one is still alive after 5 s.
fn reap_all_children() -> Vec<i32> {
    const WNOHANG: core::ffi::c_int = 1;
    const __WALL: core::ffi::c_int = 0x4000_0000;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reaped = Vec::new();
    loop {
        let mut status: core::ffi::c_int = 0;
        // SAFETY: `waitpid(-1, WNOHANG | __WALL)` reaps any exited child of this process.
        let rc = unsafe { waitpid(-1, &raw mut status, WNOHANG | __WALL) };
        if rc > 0 {
            reaped.push(rc);
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            assert_eq!(err, Errno::ECHILD.raw(), "waitpid(-1) failed");
            return reaped;
        }
        assert!(
            Instant::now() < deadline,
            "children still alive 5s after the platform was dropped: {:?}",
            children_of(std::process::id() as i32)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn pipelined_slot0_isolated_child() {
    const PR_SET_CHILD_SUBREAPER: core::ffi::c_int = 36;
    unsafe extern "C" {
        fn prctl(option: core::ffi::c_int, ...) -> core::ffi::c_int;
    }
    let on: core::ffi::c_ulong = 1;
    // SAFETY: Plain `prctl` on this process; orphaned descendants reparent to it.
    assert_eq!(unsafe { prctl(PR_SET_CHILD_SUBREAPER, on) }, 0);
    let count_open_fds = || {
        fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .count()
    };
    let host = LinuxHost::new();
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c0_0000u64;
    let stack_va = 0x00c1_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);
    let map_both = |plat: &SeccompTrapPlatform, s: SpaceId| {
        map_backing(
            plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    };

    // Warm up the process-lifetime state (stub spawner thread, sealed code memfd) with one
    // full cycle, including a run, so the fd baseline below is exact.
    {
        let plat = SeccompTrapPlatform::new().expect("warm-up platform");
        let s = plat.new_address_space().expect("warm-up space");
        map_both(&plat, s);
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("warm-up vcpu");
        let mut r = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        r.pt.x[0] = 7;
        assert_eq!(plat.run(v, s, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.pt.x[0], 7);
        plat.destroy_vcpu(v).expect("warm-up destroy_vcpu");
        plat.destroy_address_space(s).expect("warm-up destroy");
    }
    let warm_reaped = reap_all_children();
    assert!(
        warm_reaped.is_empty(),
        "warm-up cycle left reparented slot/orphan processes after drop: {warm_reaped:?}"
    );
    let warm_deadline = Instant::now() + Duration::from_secs(2);
    while open_fds()
        .values()
        .any(|t| t.contains("rvisor-arm64-systrap-shm") || t.contains("rvisor-arm64-systrap-reply"))
        && Instant::now() < warm_deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let fds_before = count_open_fds();

    let plat = SeccompTrapPlatform::new().expect("platform");
    let mut stubs = Vec::new();
    let mut parked_slot0 = Vec::new();
    for i in 0..32u32 {
        let s = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(s).expect("stub pid");
        stubs.push(pid);
        if i % 2 == 1 {
            map_both(&plat, s);
        }
        if i % 4 == 3 {
            // Let slot 0's clone land first, so destroy kills a parked, never-adopted vCPU
            // process; the other cycles destroy while the clone may still be in flight.
            let deadline = Instant::now() + Duration::from_secs(2);
            let tid = loop {
                if let [tid] = children_of(pid)[..] {
                    break tid;
                }
                assert!(
                    Instant::now() < deadline,
                    "slot 0 of stub {pid} never spawned"
                );
                std::thread::sleep(Duration::from_micros(200));
            };
            parked_slot0.push(tid);
        }
        plat.destroy_address_space(s).expect("destroy before run");
    }
    // Live spaces whose slot 0 was never adopted, torn down by the platform's `Drop`.
    for i in 0..4 {
        let s = plat.new_address_space().expect("live space");
        stubs.push(plat.stub_pid(s).expect("live stub pid"));
        if i % 2 == 0 {
            map_both(&plat, s);
        }
    }
    drop(plat);

    for &pid in &stubs {
        assert_pid_fully_reaped(pid);
    }
    for &tid in &parked_slot0 {
        assert_vcpu_process_gone(tid);
    }
    let reaped = reap_all_children();
    assert!(
        reaped.is_empty(),
        "platform left reparented slot/orphan processes after drop: {reaped:?}"
    );
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    let mut fds_after = count_open_fds();
    while fds_after > fds_before && Instant::now() < settle_deadline {
        std::thread::sleep(Duration::from_millis(1));
        fds_after = count_open_fds();
    }
    assert_eq!(
        fds_after, fds_before,
        "fd leak across 36 never-run spaces: before={fds_before}, after={fds_after}"
    );
    host.release_region(mem.id).expect("release mem");
}

/// Regression test for the lazy slot-0 adoption PID-recycling TOCTOU: if the stub is
/// externally `SIGKILL`ed after slot 0 has parked in `STATE_STUB_READY` but before the
/// first `run()`, `run()` must reject the dead stub with `ESRCH` without adopting or
/// signaling a dead/recycled `tid`, and both the first and any follow-up `run()` fail
/// cleanly.
#[test]
fn systrap_arm64_pipelined_slot0_external_kill_before_first_run_returns_esrch() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("platform");
    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c2_0000u64;
    let stack_va = 0x00c3_0000u64;
    write_region_insns(mem.base, 0, &[INSN_MOV_X8_GETPID, INSN_SVC0]);

    let space = plat.new_address_space().expect("space");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // Wait until slot 0 has cloned (so `spawn_ack_seq == 1` and `spawn_ret` is published),
    // then kill the stub externally before the first `run()`.
    let deadline = Instant::now() + Duration::from_secs(2);
    let slot0_tid = loop {
        if let [tid] = children_of(stub_pid)[..] {
            break tid;
        }
        assert!(
            Instant::now() < deadline,
            "slot 0 of stub {stub_pid} never spawned"
        );
        std::thread::sleep(Duration::from_micros(200));
    };
    // Give slot 0 a moment to reach `STATE_STUB_READY` so both fast paths are armed.
    std::thread::sleep(Duration::from_millis(2));

    // SAFETY: `stub_pid` is our live child stub process.
    assert_eq!(unsafe { kill(stub_pid, SIGKILL) }, 0);
    assert_pid_reapable_or_gone(stub_pid);
    let slot_deadline = Instant::now() + Duration::from_secs(2);
    while std::path::Path::new(&format!("/proc/{slot0_tid}")).exists()
        && Instant::now() < slot_deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::Backend(Errno::ESRCH.raw()))
    );
    // Second `run()` after failed adoption must also fail cleanly with ESRCH.
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::Backend(Errno::ESRCH.raw()))
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    assert_pid_fully_reaped(stub_pid);

    // Subcase 2: kill slot 0 directly while the stub stays alive so the stub auto-reaps
    // slot 0 (`SIGCHLD = SIG_IGN`); `adopt_spawned` must reject adoption with `ESRCH`.
    {
        let s2 = plat.new_address_space().expect("space 2");
        let stub2 = plat.stub_pid(s2).expect("stub_pid 2");
        let dl = Instant::now() + Duration::from_secs(2);
        let tid2 = loop {
            if let [tid] = children_of(stub2)[..] {
                break tid;
            }
            assert!(Instant::now() < dl, "slot 0 of stub {stub2} never spawned");
            std::thread::sleep(Duration::from_micros(200));
        };
        std::thread::sleep(Duration::from_millis(2));
        // SAFETY: `tid2` is slot 0, a child of our stub `stub2`.
        assert_eq!(unsafe { kill(tid2, SIGKILL) }, 0);
        // Wait until `tid2` is auto-reaped by `stub2` (gone completely, never a zombie).
        assert_vcpu_process_gone(tid2);

        let v2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu 2");
        let mut r2 = Arm64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(v2, s2, &mut r2),
            Err(PlatformError::Backend(Errno::ESRCH.raw()))
        );
        plat.destroy_vcpu(v2).expect("destroy_vcpu 2");
        plat.destroy_address_space(s2)
            .expect("destroy_address_space 2");
        assert_pid_fully_reaped(stub2);
    }

    host.release_region(mem.id).expect("release mem");
}
