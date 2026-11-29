#![forbid(unsafe_code)]

//! Acceptance tests for Package R7b (`brk`, `mmap`, `munmap`, `mprotect` in
//! `rvisor-kernel-sys/src/sys/`).

mod common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ,
    PROT_WRITE,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, syscall};
use rvisor_kernel_core::{Access, Prot};
use rvisor_kernel_mm::FaultError;
use rvisor_kernel_sys::{
    SyscallArgs, SyscallOutcome, dispatch_syscall_arm64, lookup_syscall_arm64,
    lookup_syscall_x86_64,
};

use common::{PAGE_U64, TestKernelEnv};

#[test]
fn r7b_brk_query_grow_shrink_and_invalid_returns_current_break() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_BRK as usize)
            .unwrap()
            .name,
        "brk"
    );
    assert_eq!(lookup_syscall_x86_64(12).unwrap().name, "brk");

    let mut env = TestKernelEnv::new_stub();
    let brk_base = 0x0000_0000_0040_0000u64;
    env.mm.init_brk(env.as_handle, brk_base).expect("init_brk");

    // brk(0) queries current break.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_BRK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(brk_base)
        );
    }

    // Grow by 2.5 pages -> maps 3 zeroed RW pages.
    let brk_grown = brk_base + 2 * PAGE_U64 + 1024;
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_BRK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [brk_grown, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(brk_grown)
        );
    }
    assert_eq!(env.mm.read_guest_u64(env.as_handle, brk_base).unwrap(), 0);
    assert_eq!(
        env.mm
            .read_guest_u64(env.as_handle, brk_base + 2 * PAGE_U64)
            .unwrap(),
        0
    );
    env.mm
        .write_guest_u64(env.as_handle, brk_base + 16, 0x1122_3344_5566_7788)
        .unwrap();
    env.mm
        .write_guest_u64(
            env.as_handle,
            brk_base + 2 * PAGE_U64 + 8,
            0xAABB_CCDD_EEFF_0011,
        )
        .unwrap();
    assert_eq!(
        env.mm
            .read_guest_u64(env.as_handle, brk_base + 2 * PAGE_U64 + 8)
            .unwrap(),
        0xAABB_CCDD_EEFF_0011
    );

    // Invalid / below-start / reserved addresses return unchanged current break (Linux semantics).
    let invalid_targets = [
        brk_base - PAGE_U64,
        ARM64_LAYOUT.low_reserved.start + 0x1000,
        ARM64_LAYOUT.vdso_reserved.start,
        ARM64_LAYOUT.sigreturn_trampoline_page,
        ARM64_LAYOUT.stub_reserved.start,
        u64::MAX,
    ];
    for target in invalid_targets {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_BRK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [target, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(brk_grown),
            "invalid brk({target:#x}) must return unchanged break"
        );
    }

    // Shrink back to 1 page -> tail pages are unmapped while surviving prefix persists.
    let brk_shrunk = brk_base + 512;
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_BRK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [brk_shrunk, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(brk_shrunk)
        );
    }
    assert_eq!(
        env.mm.read_guest_u64(env.as_handle, brk_base + 16).unwrap(),
        0x1122_3344_5566_7788
    );
    assert_eq!(
        env.mm
            .handle_fault(env.as_handle, brk_base + PAGE_U64, Access::READ),
        Err(FaultError::map_error(brk_base + PAGE_U64))
    );
    assert_eq!(
        env.mm
            .handle_fault(env.as_handle, brk_base + 2 * PAGE_U64, Access::READ),
        Err(FaultError::map_error(brk_base + 2 * PAGE_U64))
    );

    env.teardown();
}

#[test]
fn r7b_anonymous_mmap_and_munmap_enforce_h2_and_alignment() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_MMAP as usize)
            .unwrap()
            .name,
        "mmap"
    );
    assert_eq!(lookup_syscall_x86_64(9).unwrap().name, "mmap");
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_MUNMAP as usize)
            .unwrap()
            .name,
        "munmap"
    );
    assert_eq!(lookup_syscall_x86_64(11).unwrap().name, "munmap");

    let mut env = TestKernelEnv::new_stub();
    let rw = (PROT_READ | PROT_WRITE) as u64;

    // Anonymous MAP_PRIVATE allocates zeroed pages inside ARM64_LAYOUT.user_mappable.
    let anon_va = {
        let mut ctx = env.make_ctx();
        match dispatch_syscall_arm64(
            syscall::SYS_MMAP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [
                    0,
                    2 * PAGE_U64,
                    rw,
                    (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                    u64::MAX, // fd = -1
                    0,
                ],
            },
        ) {
            SyscallOutcome::Return(va) => va,
            other => panic!("expected mapped address, got {other:?}"),
        }
    };
    assert!(ARM64_LAYOUT.is_user_mappable(anon_va, 2 * PAGE_U64));
    assert_eq!(env.mm.read_guest_u64(env.as_handle, anon_va).unwrap(), 0);
    env.mm
        .write_guest_u64(env.as_handle, anon_va, 0xDEAD_BEEF_CAFE_BABE)
        .unwrap();

    // Anonymous MAP_SHARED also succeeds.
    let shared_va = {
        let mut ctx = env.make_ctx();
        match dispatch_syscall_arm64(
            syscall::SYS_MMAP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [
                    0,
                    PAGE_U64,
                    rw,
                    (MAP_SHARED | MAP_ANONYMOUS) as u64,
                    u64::MAX,
                    0,
                ],
            },
        ) {
            SyscallOutcome::Return(va) => va,
            other => panic!("expected shared anonymous mapping, got {other:?}"),
        }
    };
    assert!(ARM64_LAYOUT.is_user_mappable(shared_va, PAGE_U64));

    // File mmap without an attached VFS: no descriptor can be open, so EBADF.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, PAGE_U64, rw, MAP_PRIVATE as u64, u64::MAX, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EBADF)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, PAGE_U64, rw, MAP_PRIVATE as u64, 3, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EBADF)
        );
    }

    // MAP_FIXED_NOREPLACE onto existing mapping returns -EEXIST.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [
                        anon_va,
                        PAGE_U64,
                        rw,
                        (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE) as u64,
                        u64::MAX,
                        0,
                    ],
                }
            ),
            SyscallOutcome::Error(Errno::EEXIST)
        );
    }

    // MAP_FIXED replaces existing user mapping with fresh zeroed pages.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [
                        anon_va,
                        PAGE_U64,
                        rw,
                        (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as u64,
                        u64::MAX,
                        0,
                    ],
                }
            ),
            SyscallOutcome::Return(anon_va)
        );
    }
    assert_eq!(env.mm.read_guest_u64(env.as_handle, anon_va).unwrap(), 0);

    // MAP_FIXED refuses low_reserved, vdso_reserved (trampoline), stub_reserved, and unaligned addr.
    let forbidden_fixed = [
        ARM64_LAYOUT.low_reserved.start,
        ARM64_LAYOUT.low_reserved.end - PAGE_U64,
        ARM64_LAYOUT.vdso_reserved.start,
        ARM64_LAYOUT.sigreturn_trampoline_page,
        ARM64_LAYOUT.stub_reserved.start,
        anon_va + 1,
    ];
    for bad_addr in forbidden_fixed {
        let mut ctx = env.make_ctx();
        let out = dispatch_syscall_arm64(
            syscall::SYS_MMAP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [
                    bad_addr,
                    PAGE_U64,
                    rw,
                    (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as u64,
                    u64::MAX,
                    0,
                ],
            },
        );
        assert!(
            matches!(out, SyscallOutcome::Error(Errno::EINVAL | Errno::ENOMEM)),
            "MAP_FIXED at {bad_addr:#x} must be rejected, got {out:?}"
        );
    }

    // munmap rejects unaligned addresses, zero length, and reserved regions.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MUNMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [anon_va + 128, PAGE_U64, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MUNMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [anon_va, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        for reserved in [
            ARM64_LAYOUT.low_reserved.start,
            ARM64_LAYOUT.sigreturn_trampoline_page,
            ARM64_LAYOUT.stub_reserved.start,
        ] {
            let out = dispatch_syscall_arm64(
                syscall::SYS_MUNMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [reserved, PAGE_U64, 0, 0, 0, 0],
                },
            );
            assert!(
                matches!(out, SyscallOutcome::Error(_)),
                "munmap on reserved {reserved:#x} must fail, got {out:?}"
            );
        }

        // Valid munmap unmaps user range cleanly.
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MUNMAP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [anon_va, 2 * PAGE_U64, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(env.mm.lookup_vma(env.as_handle, anon_va).unwrap(), None);

    env.teardown();
}

#[test]
fn r7b_mprotect_updates_prot_and_protects_trampoline() {
    assert_eq!(
        lookup_syscall_arm64(syscall::SYS_MPROTECT as usize)
            .unwrap()
            .name,
        "mprotect"
    );
    assert_eq!(lookup_syscall_x86_64(10).unwrap().name, "mprotect");

    let mut env = TestKernelEnv::new_stub();
    let va = {
        let mut ctx = env.make_ctx();
        match dispatch_syscall_arm64(
            syscall::SYS_MMAP as usize,
            &mut ctx,
            &SyscallArgs {
                args: [
                    0,
                    2 * PAGE_U64,
                    (PROT_READ | PROT_WRITE) as u64,
                    (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                    u64::MAX,
                    0,
                ],
            },
        ) {
            SyscallOutcome::Return(addr) => addr,
            other => panic!("expected mmap success, got {other:?}"),
        }
    };
    env.mm
        .write_guest_u64(env.as_handle, va, 0x1234_5678)
        .unwrap();

    // RW -> R on first page.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MPROTECT as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [va, PAGE_U64, PROT_READ as u64, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(
        env.mm.lookup_vma(env.as_handle, va).unwrap().unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        env.mm
            .lookup_vma(env.as_handle, va + PAGE_U64)
            .unwrap()
            .unwrap()
            .prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        env.mm.handle_fault(env.as_handle, va, Access::WRITE),
        Err(FaultError::access_error(va))
    );

    // R -> RW on first page restores write permission.
    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_MPROTECT as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [va, PAGE_U64, (PROT_READ | PROT_WRITE) as u64, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(0)
        );
    }
    assert_eq!(
        env.mm.lookup_vma(env.as_handle, va).unwrap().unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    env.mm
        .write_guest_u64(env.as_handle, va, 0x9988_7766)
        .unwrap();
    assert_eq!(
        env.mm.read_guest_u64(env.as_handle, va).unwrap(),
        0x9988_7766
    );

    // Reject mprotect on trampoline/vdso, low_reserved, stub_reserved, and unaligned addresses.
    {
        let mut ctx = env.make_ctx();
        let cases = [
            (
                ARM64_LAYOUT.sigreturn_trampoline_page,
                PAGE_U64,
                (PROT_READ | PROT_WRITE | PROT_EXEC) as u64,
            ),
            (ARM64_LAYOUT.vdso_reserved.start, PAGE_U64, PROT_READ as u64),
            (ARM64_LAYOUT.low_reserved.start, PAGE_U64, PROT_READ as u64),
            (ARM64_LAYOUT.stub_reserved.start, PAGE_U64, PROT_READ as u64),
            (va + 16, PAGE_U64, PROT_READ as u64),
        ];
        for (addr, len, prot) in cases {
            let out = dispatch_syscall_arm64(
                syscall::SYS_MPROTECT as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [addr, len, prot, 0, 0, 0],
                },
            );
            assert!(
                matches!(out, SyscallOutcome::Error(_)),
                "mprotect({addr:#x}, {len:#x}) must fail, got {out:?}"
            );
        }
    }

    // Confirm trampoline page remains strictly READ | EXEC.
    let tramp = env
        .mm
        .lookup_vma(env.as_handle, ARM64_LAYOUT.sigreturn_trampoline_page)
        .unwrap()
        .expect("trampoline intact");
    assert_eq!(tramp.prot, Prot::READ.union(Prot::EXEC));

    env.teardown();
}
