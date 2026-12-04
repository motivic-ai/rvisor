use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::PAGE_SIZE;
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, RegionId,
    VcpuConfig,
};
use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};
use std::fs::{self, File};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::helpers::*;

/// Review PoC 1: a guest vCPU forges the spawn ack with an unrelated host pid while another
/// vCPU binds. The warden must never adopt (and so never signal) a process that is not a
/// vCPU child of this stub; it adopts the genuine child or fails closed.
#[test]
fn systrap_arm64_forged_spawn_tid_never_adopts_or_signals_a_foreign_process() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    let mut victim = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn victim"),
    );
    let victim_pid = victim.0.id() as i32;

    let forger = plat.new_vcpu(&VcpuConfig::default()).expect("forger");
    let h = start_vcpu(
        &plat,
        forger,
        space,
        H_CODE + H_OFF_SPAWN_FORGER,
        [lay.mm_req_addr, lay.shm_addr, victim_pid as u64],
    );
    std::thread::sleep(Duration::from_millis(30));

    let mut adopted = Vec::new();
    let mut failed_closed = false;
    for _ in 0..8 {
        let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        match run_at(&plat, v, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0 {
            Ok(Exit::Syscall) => {
                let s = plat.debug_vcpu_slot(space, v).expect("slot");
                assert_ne!(s.tid, victim_pid, "warden adopted the forged tid");
                assert_vcpu_process(stub_pid, s.tid);
                adopted.push(v);
            }
            Err(_) => {
                failed_closed = true;
                break;
            }
            other => panic!("unexpected exit {other:?}"),
        }
    }
    for &v in &adopted {
        let _ = plat.kick(v);
    }
    let _ = plat.kick(forger);
    let forger_exit = join_within(h, 10, "forger");
    if failed_closed {
        assert!(forger_exit.is_err(), "space must be dead: {forger_exit:?}");
    }
    let _ = plat.destroy_address_space(space);
    assert!(
        victim.0.try_wait().expect("try_wait").is_none(),
        "foreign process was signalled"
    );
}

/// Review PoCs 2 and 3: a guest vCPU forges the MM ack (`mm_ack_seq`, `mm_ret`) and clears
/// `mm_sleeping` while the warden maps. Every `map` must return only after the stub really
/// mapped the right fd at the right protection: no early `Ok`, no fd drift, no shared
/// write-through to a private file source.
#[test]
fn systrap_arm64_forged_mm_ack_never_completes_or_misassociates_a_map() {
    let _fds = fd_shared();
    const SECRET: u64 = 0x5EC2_E700_0000_0001;
    const MARKER_W: u64 = 0xBAD0_0000_0000_C0DE;
    const MARKER_F: u64 = 0xF11E_0000_0000_BEEF;
    let dir = temp_dir("forged-mm");
    let path = dir.path().join("src.bin");
    fs::write(&path, vec![0x11u8; PAGE_SIZE as usize]).expect("write src");
    let file = File::open(&path).expect("open src");

    let host = LinuxHost::new();
    let file_region = RegionId(host.register_readonly_file(file).expect("register file"));
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, _, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let forger = plat.new_vcpu(&VcpuConfig::default()).expect("forger");
    assert_eq!(
        run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0,
        Ok(Exit::Syscall)
    );
    let h = start_vcpu(
        &plat,
        forger,
        space,
        H_CODE + H_OFF_MM_FORGER,
        [lay.mm_req_addr, lay.shm_addr, 0],
    );
    std::thread::sleep(Duration::from_millis(30));

    let page = |region, va, prot| {
        plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region,
                offset: 0,
                len: PAGE_SIZE,
            }),
            prot,
        )
    };
    for round in 0..10u64 {
        let x = host.alloc_backing(PAGE_SIZE as usize).expect("x");
        let w = host.alloc_backing(PAGE_SIZE as usize).expect("w");
        write_region_bytes(x.base, 0, &(SECRET + round).to_le_bytes());
        let (va_x, va_f, va_w) = (
            0x0090_0000 + round * 0x3_0000,
            0x0091_0000 + round * 0x3_0000,
            0x0092_0000 + round * 0x3_0000,
        );
        assert_eq!(page(x.id, va_x, Prot::READ), Ok(()));
        assert_eq!(
            page(file_region, va_f, Prot::READ.union(Prot::WRITE)),
            Ok(())
        );
        assert_eq!(page(w.id, va_w, Prot::READ.union(Prot::WRITE)), Ok(()));

        // X is really mapped, read-only, at va_x.
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va_x, 0]),
            (Ok(Exit::Syscall), SECRET + round)
        );
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_x, MARKER_W]).0,
            Ok(Exit::Fault {
                addr: va_x,
                access: Access::WRITE,
            })
        );
        // The file is mapped private; W shared at its own address.
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_f, MARKER_F]).0,
            Ok(Exit::Syscall)
        );
        assert_eq!(
            run_at(&plat, worker, space, H_CODE + H_OFF_STORE, [va_w, MARKER_W]).0,
            Ok(Exit::Syscall)
        );
        assert_eq!(read_region_u64(x.base, 0), SECRET + round);
        assert_eq!(read_region_u64(w.base, 0), MARKER_W);
    }
    let _ = plat.kick(forger);
    assert_eq!(join_within(h, 10, "forger"), Ok(Exit::Kicked));
    plat.destroy_address_space(space).expect("destroy");
    let on_disk = fs::read(&path).expect("read src");
    drop(dir);
    assert!(
        on_disk.iter().all(|&b| b == 0x11),
        "guest store reached the private file source"
    );
}

/// Review M1: the MM thread used to read the received fd number back from its RW stack
/// after `recvmsg`. A guest vCPU overwrites that slot: first with a bad fd, so the real one
/// leaks, then with the leaked fd, so the next map would map the previous request's page.
/// Every map must map exactly its own page.
#[test]
fn systrap_arm64_overwritten_mm_recv_fd_never_misassociates_a_map() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, _) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let worker = plat.new_vcpu(&VcpuConfig::default()).expect("worker");
    let sprayer = plat.new_vcpu(&VcpuConfig::default()).expect("sprayer");
    assert_eq!(
        run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [H_STACK, 0]).0,
        Ok(Exit::Syscall)
    );
    let set_fd = |fd: u64| write_region_bytes(stack_host, 0x800, &fd.to_le_bytes());
    set_fd(1);
    // `cmsg.fd` sits at `sp + 96` of the MM thread's 128-byte `recvmsg` frame.
    let h = start_vcpu(
        &plat,
        sprayer,
        space,
        H_CODE + H_OFF_SPRAY,
        [lay.mm_stack_top - 32, 0, H_STACK + 0x800],
    );
    std::thread::sleep(Duration::from_millis(30));

    for i in 0..20u64 {
        let p = host.alloc_backing(PAGE_SIZE as usize).expect("page");
        write_region_bytes(p.base, 0, &(0xA000 + i).to_le_bytes());
        let va = 0x0100_0000 + i * 0x1_0000;
        let res = plat.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: p.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        );
        set_fd(0);
        let (exit, x1) = run_at(&plat, worker, space, H_CODE + H_OFF_LOAD, [va, 0]);
        match (res, exit) {
            (Ok(()), Ok(Exit::Syscall)) => assert_eq!(x1, 0xA000 + i, "wrong page at {va:#x}"),
            (Err(_), Ok(Exit::Fault { addr, .. })) if addr == va => {}
            (res, exit) => panic!("map {i}: {res:?} then load {exit:?}"),
        }
    }
    let _ = plat.kick(sprayer);
    assert_eq!(join_within(h, 10, "sprayer"), Ok(Exit::Kicked));
    plat.destroy_address_space(space).expect("destroy");
}

/// Review m4: a guest enters a hand-built `rt_sigreturn` frame whose signal mask blocks
/// `KICK_SIG`, then spins. A kick can no longer stop it, so `run()` must fail closed within
/// the kick deadline instead of hanging, and teardown must not wedge.
#[test]
fn systrap_arm64_guest_blocking_kick_signal_fails_closed() {
    let _fds = fd_shared();
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("platform"));
    let (space, stack_host, frame_host) = hostile_space(&plat, &host);
    let lay = plat.debug_stub_layout(space).expect("layout");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    write_sigframe(
        frame_host,
        H_CODE + H_OFF_MARK_SPIN,
        H_STACK + PAGE_SIZE,
        [H_STACK + 0x800, 1],
        u64::MAX,
    );
    let h = start_vcpu(
        &plat,
        vcpu,
        space,
        H_CODE + H_OFF_JUMP_SP,
        [H_FRAME, lay.vcpu_code_start, 0],
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_region_u64_acquire(stack_host, 0x800) != 1 {
        assert!(
            Instant::now() < deadline && !h.is_finished(),
            "guest never reached the frame"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let t = Instant::now();
    plat.kick(vcpu).expect("kick");
    let exit = join_within(h, 15, "unkickable vCPU");
    assert!(
        matches!(exit, Err(PlatformError::Backend(e)) if e == Errno::ESRCH.raw()),
        "{exit:?}"
    );
    assert!(t.elapsed() >= Duration::from_secs(1), "{:?}", t.elapsed());
    let _ = plat.destroy_address_space(space);
}
