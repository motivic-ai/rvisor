#![forbid(unsafe_code)]

//! Acceptance tests for Package R7a (`rvisor-kernel-sys` v0: run loop,
//! generated-table dispatch, static arm64 ELF loader, and core process syscalls
//! `getpid`, `set_tid_address`, `exit`, `exit_group`).

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use rvisor_kernel_abi::elf::{
    AT_ENTRY, AT_EXECFN, AT_NULL, AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, SIGRETURN_TRAMPOLINE_BYTES, syscall};
use rvisor_kernel_arch::stack::parse_elf64;
use rvisor_kernel_core::{Platform, Prot, VcpuConfig};
use rvisor_kernel_mm::{MappingKind, align_down, align_up};
use rvisor_kernel_sys::{
    ElfLoadSpec, RunLoopHooks, SyscallArgs, SyscallOutcome, TaskExit, dispatch_syscall_arm64,
    elf::elf_flags_to_prot, load_static_elf64, lookup_syscall_arm64, lookup_syscall_x86_64,
    run_task_loop_with_hooks, sys,
};
use rvisor_kernel_table::{Handle, held_lock_count};
use rvisor_kernel_task::{DeferredAction, DeferredItem};

use common::{AARCH64_MOV_X0_SP, PAGE_U64, TestKernelEnv, aarch64_movz};

#[test]
fn r7a_static_elf_loader_maps_segments_stack_auxv_and_trampoline() {
    let image = common::load_arm64_fixture("spinloop");
    let parsed = parse_elf64::<Arm64>(&image).expect("parse spinloop ELF64");

    let env = TestKernelEnv::new_stub();
    let argv: &[&[u8]] = &[b"/bin/spinloop", b"--mode=test"];
    let envp: &[&[u8]] = &[b"PATH=/bin", b"RVISOR=1"];
    let random = [
        0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED, 0xFE,
        0x0F,
    ];
    let mut spec = ElfLoadSpec::new(argv, envp);
    spec.random = random;

    let loaded = load_static_elf64(&env.mm, &env.thread, env.as_handle, &image, &spec)
        .expect("load_static_elf64");

    // (4) Initial pc equals ELF entry point.
    assert_eq!(loaded.entry_point, parsed.ehdr.e_entry + loaded.load_bias);
    assert_eq!(loaded.initial_regs.pt.pc, loaded.entry_point);
    assert_eq!(loaded.initial_regs.pt.sp, loaded.initial_sp);

    // (1) Every PT_LOAD segment is mapped with matching R/W/X permissions and zero-filled BSS.
    let mut verified_bss = false;
    for seg in parsed.phdrs.iter().filter(|p| p.is_load() && p.p_memsz > 0) {
        let vaddr = loaded.load_bias + seg.p_vaddr;
        let page_start = align_down(vaddr, PAGE_U64);
        let page_end = align_up(vaddr + seg.p_memsz, PAGE_U64).unwrap();
        let expected_prot = elf_flags_to_prot(seg.p_flags);

        let vma = env
            .mm
            .lookup_vma(env.as_handle, vaddr)
            .expect("lookup_vma")
            .expect("PT_LOAD VMA mapped");
        assert_eq!(vma.start, page_start);
        assert_eq!(vma.prot, expected_prot);
        assert_eq!(vma.kind, MappingKind::ElfLoad);
        // BSS pages past the last file page are a lazy anonymous mapping, as on Linux.
        if vma.end < page_end {
            let bss = env
                .mm
                .lookup_vma(env.as_handle, vma.end)
                .expect("lookup_vma")
                .expect("BSS VMA mapped");
            assert_eq!((bss.start, bss.end), (vma.end, page_end));
            assert_eq!(bss.prot, expected_prot);
        } else {
            assert_eq!(vma.end, page_end);
        }

        // Verify initial file bytes match guest memory.
        let sample_len = (seg.p_filesz as usize).min(256);
        if sample_len > 0 {
            let mut got = vec![0u8; sample_len];
            env.mm
                .copy_in(env.as_handle, vaddr, &mut got)
                .expect("copy_in PT_LOAD bytes");
            let file_start = seg.p_offset as usize;
            assert_eq!(&got[..], &image[file_start..file_start + sample_len]);
        }

        // Verify BSS (`memsz > filesz`) is zero-filled.
        if seg.p_memsz > seg.p_filesz {
            let bss_len = (seg.p_memsz - seg.p_filesz) as usize;
            let mut bss = vec![0xFFu8; bss_len];
            env.mm
                .copy_in(env.as_handle, vaddr + seg.p_filesz, &mut bss)
                .expect("copy_in BSS bytes");
            assert!(
                bss.iter().all(|&b| b == 0),
                "BSS range [{:#x}, {:#x}) must be zero-filled",
                vaddr + seg.p_filesz,
                vaddr + seg.p_memsz
            );
            verified_bss = true;
        }
    }
    assert!(
        verified_bss,
        "spinloop fixture must exercise non-empty BSS (memsz > filesz)"
    );
    assert!(loaded.brk_start >= ARM64_LAYOUT.user_mappable.start);
    assert_eq!(env.mm.current_brk(env.as_handle).unwrap(), loaded.brk_start);

    // (2) Initial guest stack is 16-byte aligned and contains argc, argv, envp, and auxv.
    let sp = loaded.initial_sp;
    assert_eq!(sp % 16, 0, "initial guest sp must be 16-byte aligned");

    let mut cur = sp;
    let argc = env.mm.read_guest_u64(env.as_handle, cur).unwrap();
    assert_eq!(argc, argv.len() as u64);
    cur += 8;

    for expected_arg in argv {
        let ptr = env.mm.read_guest_u64(env.as_handle, cur).unwrap();
        cur += 8;
        let mut buf = vec![0u8; expected_arg.len() + 1];
        env.mm.copy_in(env.as_handle, ptr, &mut buf).unwrap();
        assert_eq!(&buf[..expected_arg.len()], *expected_arg);
        assert_eq!(buf[expected_arg.len()], 0);
    }
    assert_eq!(env.mm.read_guest_u64(env.as_handle, cur).unwrap(), 0);
    cur += 8;

    for expected_env in envp {
        let ptr = env.mm.read_guest_u64(env.as_handle, cur).unwrap();
        cur += 8;
        let mut buf = vec![0u8; expected_env.len() + 1];
        env.mm.copy_in(env.as_handle, ptr, &mut buf).unwrap();
        assert_eq!(&buf[..expected_env.len()], *expected_env);
        assert_eq!(buf[expected_env.len()], 0);
    }
    assert_eq!(env.mm.read_guest_u64(env.as_handle, cur).unwrap(), 0);
    cur += 8;

    let mut auxv_pairs = Vec::new();
    loop {
        let key = env.mm.read_guest_u64(env.as_handle, cur).unwrap();
        let val = env.mm.read_guest_u64(env.as_handle, cur + 8).unwrap();
        cur += 16;
        if key == AT_NULL {
            assert_eq!(val, 0);
            break;
        }
        auxv_pairs.push((key, val));
    }

    let find_aux = |k: u64| auxv_pairs.iter().find(|&&(ak, _)| ak == k).map(|&(_, v)| v);
    assert_eq!(find_aux(AT_PAGESZ), Some(4096));
    assert_eq!(find_aux(AT_PHDR), loaded.phdr_vaddr);
    assert!(find_aux(AT_PHDR).is_some());
    assert_eq!(find_aux(AT_PHENT), Some(56));
    assert_eq!(find_aux(AT_PHNUM), Some(u64::from(parsed.ehdr.e_phnum)));
    assert_eq!(find_aux(AT_ENTRY), Some(loaded.entry_point));

    let random_ptr = find_aux(AT_RANDOM).expect("AT_RANDOM present");
    let mut guest_random = [0u8; 16];
    env.mm
        .copy_in(env.as_handle, random_ptr, &mut guest_random)
        .unwrap();
    assert_eq!(guest_random, random);

    let platform_ptr = find_aux(AT_PLATFORM).expect("AT_PLATFORM present");
    let mut plat_buf = [0u8; 8];
    env.mm
        .copy_in(env.as_handle, platform_ptr, &mut plat_buf)
        .unwrap();
    assert_eq!(&plat_buf, b"aarch64\0");

    let execfn_ptr = find_aux(AT_EXECFN).expect("AT_EXECFN present");
    let mut execfn_buf = vec![0u8; argv[0].len() + 1];
    env.mm
        .copy_in(env.as_handle, execfn_ptr, &mut execfn_buf)
        .unwrap();
    assert_eq!(&execfn_buf[..argv[0].len()], argv[0]);
    assert_eq!(execfn_buf[argv[0].len()], 0);

    // (3) ARM64_LAYOUT.sigreturn_trampoline_page is mapped read+exec (never writable).
    let tramp_vma = env
        .mm
        .lookup_vma(env.as_handle, ARM64_LAYOUT.sigreturn_trampoline_page)
        .unwrap()
        .expect("trampoline VMA present");
    assert_eq!(tramp_vma.kind, MappingKind::Trampoline);
    assert_eq!(tramp_vma.prot, Prot::READ.union(Prot::EXEC));
    assert!(!tramp_vma.prot.write());

    let mut tramp_bytes = [0u8; 8];
    env.mm
        .copy_in(
            env.as_handle,
            ARM64_LAYOUT.sigreturn_trampoline_addr,
            &mut tramp_bytes,
        )
        .unwrap();
    assert_eq!(tramp_bytes, SIGRETURN_TRAMPOLINE_BYTES);

    env.teardown();
}

#[test]
fn r7a_core_syscalls_registered_one_file_each_and_unknown_enosys() {
    // Verify individual one-file-per-item source files exist in src/sys/.
    let sys_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("sys");
    for name in ["getpid", "set_tid_address", "exit", "exit_group"] {
        assert!(
            sys_dir.join(format!("{name}.rs")).is_file(),
            "missing one-file-per-item syscall file src/sys/{name}.rs"
        );
    }

    // Verify all 4 are registered in both generated tables and REGISTERED_SYSCALLS.
    let expected = [
        ("getpid", syscall::SYS_GETPID as usize, 39usize),
        (
            "set_tid_address",
            syscall::SYS_SET_TID_ADDRESS as usize,
            218usize,
        ),
        ("exit", syscall::SYS_EXIT as usize, 60usize),
        ("exit_group", syscall::SYS_EXIT_GROUP as usize, 231usize),
    ];
    for (name, nr_arm64, nr_x86_64) in expected {
        let e_arm = lookup_syscall_arm64(nr_arm64).expect("registered on arm64");
        assert_eq!(e_arm.name, name);
        let e_x86 = lookup_syscall_x86_64(nr_x86_64).expect("registered on x86_64");
        assert_eq!(e_x86.name, name);
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .expect("present in REGISTERED_SYSCALLS");
        assert_eq!(spec.nr_arm64, Some(nr_arm64));
        assert_eq!(spec.nr_x86_64, Some(nr_x86_64));
    }

    let mut env = TestKernelEnv::new_stub();
    let expected_pid = u64::from(env.tgid);
    let expected_tid = u64::from(env.tid);
    let tidptr = 0x0000_0000_1234_5000u64;

    {
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_GETPID as usize,
                &mut ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(expected_pid)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_SET_TID_ADDRESS as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [tidptr, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::Return(expected_tid)
        );
        assert_eq!(ctx.tasks.private_state(ctx.owner).clear_child_tid, tidptr);

        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_EXIT as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0x123, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::ExitTask(0x23)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                syscall::SYS_EXIT_GROUP as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [42, 0, 0, 0, 0, 0]
                }
            ),
            SyscallOutcome::ExitGroup(42)
        );

        // Unregistered syscall returns -ENOSYS.
        assert_eq!(
            dispatch_syscall_arm64(499, &mut ctx, &SyscallArgs::default()),
            SyscallOutcome::Error(Errno::ENOSYS)
        );
    }

    assert!(env.tasks.is_group_exiting(env.thread_group));
    assert_eq!(
        env.tasks.thread_group_exit_status(env.thread_group),
        Some((true, 42))
    );

    env.teardown();
}

#[test]
fn r7a_run_loop_executes_arm64_guest_to_exit_group_on_linux() {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    let env = TestKernelEnv::with_platform(common::ptrace_platform());

    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    let env = {
        let host = common::mock_host();
        TestKernelEnv::with_platform(common::Arm64MockPlatform::new(host))
    };

    run_arm64_guest_to_exit_group(env);
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r7a_run_loop_executes_arm64_guest_to_exit_group_on_seccomp_trap() {
    run_arm64_guest_to_exit_group(TestKernelEnv::with_platform(common::systrap_platform()));
}

fn run_arm64_guest_to_exit_group<P: Platform>(mut env: TestKernelEnv<P>) {
    // Real AArch64 static ELF64 program:
    //   movz x8, #172      ; SYS_getpid
    //   svc  #0
    //   mov  x0, sp        ; tidptr = sp
    //   movz x8, #96       ; SYS_set_tid_address
    //   svc  #0
    //   movz x0, #42       ; status = 42
    //   movz x8, #94       ; SYS_exit_group
    //   svc  #0
    let entry_va = 0x0000_0000_0040_0100u64;
    let code = [
        aarch64_movz(8, syscall::SYS_GETPID as u16),
        rvisor_kernel_arch::arm64::SVC_0_INSN,
        AARCH64_MOV_X0_SP,
        aarch64_movz(8, syscall::SYS_SET_TID_ADDRESS as u16),
        rvisor_kernel_arch::arm64::SVC_0_INSN,
        aarch64_movz(0, 42),
        aarch64_movz(8, syscall::SYS_EXIT_GROUP as u16),
        rvisor_kernel_arch::arm64::SVC_0_INSN,
    ];
    let elf_bytes = common::build_minimal_arm64_elf(&code, entry_va);

    let loaded = load_static_elf64(
        &env.mm,
        &env.thread,
        env.as_handle,
        &elf_bytes,
        &ElfLoadSpec::new(&[b"/bin/minimal"], &[]),
    )
    .expect("load minimal arm64 ELF64");
    env.tasks
        .store_general_regs(env.owner.as_mut().unwrap(), loaded.initial_regs);

    // Enqueue a deferred item onto the task's private DeferredList so we verify the
    // run loop drains it with held_lock_count() == 0 on syscall exit!
    let sentinel_target = 0xDEAD_BEEFu64;
    let sentinel_key = 0x1234_5678u64;
    {
        let pool = Arc::clone(env.tasks.deferred_pool());
        let item = DeferredItem::epoll_wake(
            Handle::INVALID,
            Handle::INVALID,
            sentinel_target,
            sentinel_key,
            1,
            0x01,
        );
        env.tasks
            .private_state_mut(env.owner.as_mut().unwrap())
            .deferred
            .push(&pool, &env.thread, item)
            .expect("push deferred item");
    }

    #[derive(Default)]
    struct TraceHooks {
        syscalls: Vec<(u64, SyscallOutcome)>,
        drained_actions: Vec<DeferredAction>,
    }

    impl RunLoopHooks for TraceHooks {
        fn on_syscall_exit(&mut self, nr: u64, outcome: SyscallOutcome) {
            self.syscalls.push((nr, outcome));
        }

        fn on_deferred_action(&mut self, action: DeferredAction) {
            assert_eq!(
                held_lock_count(),
                0,
                "deferred actions MUST run with zero kernel locks held"
            );
            self.drained_actions.push(action);
        }
    }

    let pspace = env
        .mm
        .platform_space(env.as_handle)
        .expect("platform_space");
    let vcpu = env
        .platform
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut hooks = TraceHooks::default();
    let owner = env.owner.take().unwrap();
    let outcome = run_task_loop_with_hooks(
        env.platform.as_ref(),
        &env.mm,
        &env.tasks,
        vcpu,
        pspace,
        owner,
        env.thread_group,
        env.as_handle,
        &mut env.thread,
        &mut hooks,
    )
    .expect("run_task_loop_with_hooks");
    let _ = env.platform.destroy_vcpu(vcpu);
    env.owner = Some(outcome.owner);

    assert_eq!(outcome.exit, TaskExit::GroupExited(42));
    assert_eq!(
        hooks.syscalls,
        vec![
            (
                syscall::SYS_GETPID,
                SyscallOutcome::Return(u64::from(env.tgid))
            ),
            (
                syscall::SYS_SET_TID_ADDRESS,
                SyscallOutcome::Return(u64::from(env.tid))
            ),
            (syscall::SYS_EXIT_GROUP, SyscallOutcome::ExitGroup(42)),
        ]
    );
    assert_eq!(
        env.tasks.private_state(env.owner_ref()).clear_child_tid,
        loaded.initial_sp
    );
    assert_eq!(hooks.drained_actions.len(), 1);
    assert!(matches!(
        hooks.drained_actions[0],
        DeferredAction::EpollWake {
            target,
            key,
            ..
        } if target == sentinel_target && key == sentinel_key
    ));
    assert_eq!(outcome.stats.deferred_drained, 1);
    assert!(env.tasks.private_state(env.owner_ref()).deferred.is_empty());

    env.teardown();
}
