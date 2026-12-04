//! Usertrap syscall-site patching unit tests for Linux x86-64 `systrap`.

use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_core::{Exit, ExtentRun, GuestRange, MapSource, Platform, Prot, VcpuConfig};

use super::super::super::SeccompTrapConfig;
use super::super::abi::has_kernel_fsgsbase;
use super::super::platform::SeccompTrapPlatform;
use super::super::stub_asm::{
    __rvisor_stub_code_start, __rvisor_stub_ut_slow_resume, __rvisor_stub_ut_tail,
    __rvisor_stub_ut_tail_end, __rvisor_stub_vcpu_start,
};
use super::{assert_pid_fully_reaped, wait_for_pool_ready};
use crate::host::BackingRegistry;

#[test]
fn usertrap_resume_tail_covers_everything_after_the_command_loop() {
    let start = (&raw const __rvisor_stub_code_start) as usize;
    let tail = (&raw const __rvisor_stub_ut_tail) as usize;
    let end = (&raw const __rvisor_stub_ut_tail_end) as usize;
    let slow = (&raw const __rvisor_stub_ut_slow_resume) as usize;
    // SAFETY: All three symbols lie inside the stub's `.text` blob.
    let byte = |a: usize| unsafe { core::ptr::read((a) as *const u8) };
    // The tail starts right after `call rel32` (`e8`) into the command loop.
    assert_eq!(byte(tail - 5), 0xe8);
    let rel = i32::from_le_bytes([
        byte(tail - 4),
        byte(tail - 3),
        byte(tail - 2),
        byte(tail - 1),
    ]);
    let target = tail.wrapping_add_signed(rel as isize);
    assert!(target >= (&raw const __rvisor_stub_vcpu_start) as usize && target < tail);
    // ...and ends with `jmp gs:[ut_ret]` (`65 ff 24 25 disp32`), then the slow-resume `ud2`.
    assert_eq!([byte(slow), byte(slow + 1)], [0x0f, 0x0b]);
    assert_eq!(slow + 2, end);
    assert_eq!(
        [
            byte(slow - 8),
            byte(slow - 7),
            byte(slow - 6),
            byte(slow - 5)
        ],
        [0x65, 0xff, 0x24, 0x25]
    );
    assert!(start < tail && tail < slow);
}

#[test]
fn stub_pool_pooled_space_writable_alias_drops_usertrap_patches() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::Host;

    if !has_kernel_fsgsbase() {
        eprintln!("skipping: no FSGSBASE, patching is off");
        return;
    }

    const CODE_VA: u64 = 0x0100_0000;
    const ALIAS_VA: u64 = 0x0200_0000;
    const SYS_GETPID: u64 = 39;
    let threshold = SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&registry),
        SeccompTrapConfig::default()
            .with_patch_threshold(threshold)
            .with_stub_pool_size(1),
    )
    .expect("plat");

    wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
    let pooled_pids = plat.debug_pooled_stub_pids();
    let space = plat.new_address_space().expect("pooled space");
    let pid = plat.stub_pid(space).expect("stub pid");
    assert!(
        pooled_pids.contains(&pid),
        "expected pooled stub hit: pid {pid} not in {pooled_pids:?}"
    );

    let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
    // `L: mov eax, 39; syscall; jmp L`
    let code: [u8; 9] = [0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf7];
    // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
    }

    plat.map(
        space,
        GuestRange::new(CODE_VA, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let hammer = |n: u32| {
        for _ in 0..n {
            let mut regs = X86_64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.orig_rax, SYS_GETPID);
        }
    };

    hammer(threshold + 2);
    assert_eq!(
        plat.debug_usertrap_stats(space)
            .expect("usertrap stats")
            .patched_sites,
        1
    );

    let code_mapping = || -> String {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("maps");
        let want = format!("{CODE_VA:08x}-");
        maps.lines()
            .find(|l| l.starts_with(&want))
            .unwrap_or_default()
            .to_owned()
    };
    assert!(code_mapping().contains("rvisor-usertrap"));

    let other = plat.new_address_space().expect("second space");
    let other_pid = plat.stub_pid(other).expect("other pid");
    plat.map(
        other,
        GuestRange::new(ALIAS_VA, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("writable alias in second space");

    assert_eq!(
        plat.debug_usertrap_stats(space)
            .expect("usertrap stats")
            .patched_sites,
        0,
        "writable alias in second space must drop patched site in pooled space"
    );
    assert!(
        !code_mapping().contains("rvisor-usertrap"),
        "pooled space still maps rvisor-usertrap after writable alias"
    );

    hammer(threshold * 2);
    assert_eq!(
        plat.debug_usertrap_stats(space)
            .expect("usertrap stats")
            .patched_sites,
        0,
        "a page with a writable alias is never re-patched"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(other).expect("destroy other");
    plat.destroy_address_space(space).expect("destroy space");
    let mut pids = vec![pid, other_pid];
    pids.extend(plat.debug_pooled_stub_pids());
    drop(plat);
    pids.sort_unstable();
    pids.dedup();
    for p in pids {
        assert_pid_fully_reaped(p);
    }
    host.release_region(code_reg.id).expect("release");
}
