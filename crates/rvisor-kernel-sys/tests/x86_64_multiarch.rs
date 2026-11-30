#![forbid(unsafe_code)]

//! Portable multi-architecture (`x86_64` + `g1-adjacent`) tests for `rvisor-kernel-sys`.
//!
//! Runs unconditionally on EVERY host architecture (`x86_64`, `aarch64`, macOS)
//! without requiring Linux `ptrace` or KVM, verifying:
//! 1. All 10 newly added one-file-per-item syscalls (`arch_prctl`, `gettid`,
//!    `getppid`, `getuid`, `getgid`, `geteuid`, `getegid`, `clock_getres`,
//!    `sigaltstack`, `writev`) across both `SYSCALL_TABLE_ARM64` and `SYSCALL_TABLE_X86_64`.
//! 2. Multi-arch static ELF64 loader (`EM_X86_64` `ET_EXEC` and `ET_DYN` PIE,
//!    `AT_PLATFORM = "x86_64"`, Rule H2 trampoline verification, cross-arch rejection).
//! 3. x86-64 signal delivery (128-byte System V red zone, `SA_RESTORER` vs Rule H2
//!    trampoline, `SA_ONSTACK`, `DF`/`TF`/`RF` clearing, `rt_sigreturn` GPR +
//!    `fs_base` + FXSAVE FP restoration, `eflags` sanitization, corrupt frame `SIGSEGV`,
//!    and 2-byte `rip` syscall restart matrix).
//! 4. x86-64 `run_task_loop_with_hooks` lazy 512-byte FXSAVE FP sync across signal
//!    delivery, `rt_sigreturn`, and stop-the-world park/unpark.

mod common;

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::elf::{
    AT_ENTRY, AT_PAGESZ, AT_PLATFORM, ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, EM_X86_64,
    ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_W, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTART, SA_RESTORER, SIGSEGV, SIGTERM, SIGUSR1, SS_DISABLE,
    SS_ONSTACK, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, Timespec};
use rvisor_kernel_arch::arm64::syscall as arm64_sys;
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr, ElfError};
use rvisor_kernel_arch::x86_64::{
    FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2_SIZE, FpState as X86_64FpState,
    FpxSwBytes, Regs as X86_64Regs, SIGRETURN_TRAMPOLINE_BYTES, USER_CS, USER_DS, X86_64,
    X86_64_LAYOUT, XSTATE_MIN_SIZE, arch_prctl as x86_prctl, eflags, syscall as x86_sys,
};
use rvisor_kernel_arch::{
    AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs, SignalFrameLayout,
};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_sys::{
    DEFAULT_STACK_SIZE, ElfLoadError, ElfLoadSpec, RestartKind, RunLoopHooks, SignalDeliveryResult,
    SyscallArgs, SyscallOutcome, TaskExit, arm_syscall_restart_for_arch, deliver_pending_signals,
    dispatch_syscall_arm64, dispatch_syscall_x86_64, load_static_elf64, load_x86_64_fp_state,
    load_x86_64_general_regs, load_x86_64_regs, lookup_syscall_arm64, lookup_syscall_x86_64,
    run_task_loop_with_hooks, store_x86_64_general_regs, store_x86_64_regs, sys,
};
use rvisor_kernel_task::ForkOptions;

use common::{MappedPageMeta, PAGE_U64, TestKernelEnv};

// ============================================================================
// Portable X86_64StubPlatform (runs identically on x86_64, arm64, macOS)
// ============================================================================

#[cfg(target_arch = "x86_64")]
#[inline]
fn plat_to_x86(r: &PlatformRegs) -> X86_64Regs {
    *r
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn x86_to_plat(dst: &mut PlatformRegs, src: &X86_64Regs) {
    *dst = *src;
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn plat_to_x86(r: &PlatformRegs) -> X86_64Regs {
    let g = rvisor_kernel_task::TaskGeneralRegs::from_arch(*r);
    rvisor_kernel_sys::task_general_regs_to_x86_64(&g)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn x86_to_plat(dst: &mut PlatformRegs, src: &X86_64Regs) {
    *dst = rvisor_kernel_sys::x86_64_to_task_general_regs(*src).to_arch();
}

type X86ScriptStep =
    Box<dyn FnMut(&mut X86_64Regs, &mut [u8; X86_64FpState::FXSAVE_SIZE]) -> Exit + Send>;

struct X86StubVcpu {
    steps: Mutex<VecDeque<X86ScriptStep>>,
    fp: Mutex<[u8; X86_64FpState::FXSAVE_SIZE]>,
}

struct X86_64StubPlatform {
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, MappedPageMeta>>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<X86StubVcpu>>>,
}

impl X86_64StubPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
        })
    }

    fn push_step<F>(&self, vcpu: VcpuId, f: F)
    where
        F: FnMut(&mut X86_64Regs, &mut [u8; X86_64FpState::FXSAVE_SIZE]) -> Exit + Send + 'static,
    {
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .expect("valid vcpu");
        entry.steps.lock().unwrap().push_back(Box::new(f));
    }

    fn read_fp(&self, vcpu: VcpuId) -> X86_64FpState {
        let mut buf = [0u8; X86_64FpState::FXSAVE_SIZE];
        self.get_fp_state(vcpu, &mut buf).expect("get_fp_state");
        X86_64FpState::from_le_bytes(&buf)
    }

    fn validate_range(&self, at: GuestRange, allow_trampoline: bool) -> Result<(), PlatformError> {
        if at.len == 0 || !at.is_page_aligned(X86_64_LAYOUT.page_size) || at.end().is_none() {
            return Err(PlatformError::InvalidAddress);
        }
        if allow_trampoline
            && at.start == X86_64_LAYOUT.sigreturn_trampoline_page
            && at.len == X86_64_LAYOUT.page_size
        {
            return Ok(());
        }
        if X86_64_LAYOUT.is_user_mappable(at.start, at.len) {
            Ok(())
        } else {
            Err(PlatformError::InvalidAddress)
        }
    }
}

impl Platform for X86_64StubPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: X86_64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, RwLock::new(BTreeMap::new()));
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces
            .write()
            .unwrap()
            .remove(&space)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut map = self.vcpus.write().unwrap();
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        map.insert(
            cfg.id,
            Arc::new(X86StubVcpu {
                steps: Mutex::new(VecDeque::new()),
                fp: Mutex::new(X86_64FpState::default_user().to_le_bytes()),
            }),
        );
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap()
            .remove(&vcpu)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.validate_range(at, true)?;
        let MapSource::Extents(run) = src else {
            return Err(PlatformError::Unsupported);
        };
        let spaces = self.spaces.read().unwrap();
        let sp = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = sp.write().unwrap();
        for p in 0..(at.len / X86_64_LAYOUT.page_size) {
            let va = at.start + p * X86_64_LAYOUT.page_size;
            pages.insert(
                va,
                MappedPageMeta {
                    region: run.region,
                    offset: run.offset + p * X86_64_LAYOUT.page_size,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        self.validate_range(at, false)?;
        let spaces = self.spaces.read().unwrap();
        let sp = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = sp.write().unwrap();
        for p in 0..(at.len / X86_64_LAYOUT.page_size) {
            let va = at.start + p * X86_64_LAYOUT.page_size;
            if let Some(entry) = pages.get_mut(&va) {
                entry.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.validate_range(at, true)?;
        let spaces = self.spaces.read().unwrap();
        let sp = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = sp.write().unwrap();
        for p in 0..(at.len / X86_64_LAYOUT.page_size) {
            let va = at.start + p * X86_64_LAYOUT.page_size;
            pages.remove(&va);
        }
        Ok(())
    }

    fn run(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        if !self.spaces.read().unwrap().contains_key(&space) {
            return Err(PlatformError::InvalidArgument);
        }
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        let mut x86 = plat_to_x86(regs);
        let popped = entry.steps.lock().unwrap().pop_front();
        let exit = if let Some(mut step) = popped {
            let mut fp = entry.fp.lock().unwrap();
            step(&mut x86, &mut fp)
        } else {
            Exit::Kicked
        };
        x86_to_plat(regs, &x86);
        Ok(exit)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < X86_64FpState::FXSAVE_SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        out[..X86_64FpState::FXSAVE_SIZE].copy_from_slice(&*entry.fp.lock().unwrap());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < X86_64FpState::FXSAVE_SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        entry
            .fp
            .lock()
            .unwrap()
            .copy_from_slice(&data[..X86_64FpState::FXSAVE_SIZE]);
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

fn build_minimal_x86_64_elf(code: &[u8], e_type: u16, base_vaddr: u64) -> Vec<u8> {
    let code_off = ELF64_EHDR_SIZE + ELF64_PHDR_SIZE * 2;
    let total_len = code_off + code.len();
    let mut img = vec![0u8; total_len];

    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type,
        e_machine: EM_X86_64,
        e_version: u32::from(EV_CURRENT),
        e_entry: base_vaddr + code_off as u64,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 2,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

    let text_phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: base_vaddr,
        p_paddr: base_vaddr,
        p_filesz: total_len as u64,
        p_memsz: total_len as u64,
        p_align: PAGE_U64,
    };
    let bss_phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_W,
        p_offset: 0,
        p_vaddr: base_vaddr + PAGE_U64,
        p_paddr: base_vaddr + PAGE_U64,
        p_filesz: 0,
        p_memsz: PAGE_U64,
        p_align: PAGE_U64,
    };
    img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&text_phdr.to_bytes());
    img[ELF64_EHDR_SIZE + ELF64_PHDR_SIZE..ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE]
        .copy_from_slice(&bss_phdr.to_bytes());
    img[code_off..code_off + code.len()].copy_from_slice(code);
    img
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn x86_64_and_g1_adjacent_syscalls_dispatch_and_semantics() {
    // 1. Verify build-time multi-arch registration of all 10 new syscalls.
    let expected: &[(&str, Option<usize>, Option<usize>)] = &[
        ("arch_prctl", None, Some(x86_sys::SYS_ARCH_PRCTL as usize)),
        (
            "gettid",
            Some(arm64_sys::SYS_GETTID as usize),
            Some(x86_sys::SYS_GETTID as usize),
        ),
        (
            "getppid",
            Some(arm64_sys::SYS_GETPPID as usize),
            Some(x86_sys::SYS_GETPPID as usize),
        ),
        (
            "getuid",
            Some(arm64_sys::SYS_GETUID as usize),
            Some(x86_sys::SYS_GETUID as usize),
        ),
        (
            "getgid",
            Some(arm64_sys::SYS_GETGID as usize),
            Some(x86_sys::SYS_GETGID as usize),
        ),
        (
            "geteuid",
            Some(arm64_sys::SYS_GETEUID as usize),
            Some(x86_sys::SYS_GETEUID as usize),
        ),
        (
            "getegid",
            Some(arm64_sys::SYS_GETEGID as usize),
            Some(x86_sys::SYS_GETEGID as usize),
        ),
        (
            "clock_getres",
            Some(arm64_sys::SYS_CLOCK_GETRES as usize),
            Some(x86_sys::SYS_CLOCK_GETRES as usize),
        ),
        (
            "sigaltstack",
            Some(arm64_sys::SYS_SIGALTSTACK as usize),
            Some(x86_sys::SYS_SIGALTSTACK as usize),
        ),
        (
            "writev",
            Some(arm64_sys::SYS_WRITEV as usize),
            Some(x86_sys::SYS_WRITEV as usize),
        ),
    ];

    for &(name, nr_arm64, nr_x86_64) in expected {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing REGISTERED_SYSCALLS entry `{name}`"));
        assert_eq!(spec.nr_arm64, nr_arm64, "arm64 nr for {name}");
        assert_eq!(spec.nr_x86_64, nr_x86_64, "x86_64 nr for {name}");
        if let Some(nr) = nr_arm64 {
            assert_eq!(lookup_syscall_arm64(nr).unwrap().name, name);
        }
        if let Some(nr) = nr_x86_64 {
            assert_eq!(lookup_syscall_x86_64(nr).unwrap().name, name);
        }
    }

    let mut env = TestKernelEnv::with_platform(X86_64StubPlatform::new());
    let rw_page = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            2 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("map rw scratch");

    // 2. arch_prctl: FS/GS set & get, non-canonical / stub_reserved rejection, unknown code.
    {
        let mut ctx = env.make_ctx();
        let tls_addr = rw_page + 0x100;
        let out_ptr = rw_page + 0x200;

        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_SET_FS, tls_addr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            load_x86_64_general_regs(ctx.tasks, ctx.owner).fs_base,
            tls_addr
        );
        assert_eq!(load_x86_64_general_regs(ctx.tasks, ctx.owner).fs, 0);

        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_GET_FS, out_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        let mut got = [0u8; 8];
        ctx.copy_in(out_ptr, &mut got).unwrap();
        assert_eq!(u64::from_le_bytes(got), tls_addr);

        let gs_addr = rw_page + 0x300;
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_SET_GS, gs_addr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_GET_GS, out_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        ctx.copy_in(out_ptr, &mut got).unwrap();
        assert_eq!(u64::from_le_bytes(got), gs_addr);

        // Non-canonical and stub_reserved addresses must be rejected with -EPERM.
        for bad_addr in [
            0x0000_7f00_0000_0000u64,
            0x0000_8000_0000_0000u64,
            0xffff_8000_0000_0000u64,
            u64::MAX,
        ] {
            assert_eq!(
                dispatch_syscall_x86_64(
                    x86_sys::SYS_ARCH_PRCTL as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [x86_prctl::ARCH_SET_FS, bad_addr, 0, 0, 0, 0],
                    }
                ),
                SyscallOutcome::Error(Errno::EPERM)
            );
            assert_eq!(
                dispatch_syscall_x86_64(
                    x86_sys::SYS_ARCH_PRCTL as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [x86_prctl::ARCH_SET_GS, bad_addr, 0, 0, 0, 0],
                    }
                ),
                SyscallOutcome::Error(Errno::EPERM)
            );
        }
        // Unknown code -> -EINVAL; unmapped GET_FS pointer -> -EFAULT.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0x9999, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_GET_FS, 0x2000, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }

    // 3. Identity & credential syscalls: gettid, getppid (init=0 and child=parent), get*id=0.
    {
        let expected_tid = env.tid as u64;
        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_GETTID as usize,
                &mut ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(expected_tid)
        );
        assert_eq!(
            dispatch_syscall_arm64(
                arm64_sys::SYS_GETTID as usize,
                &mut ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(expected_tid)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_GETPPID as usize,
                &mut ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(0)
        );
        for (arm_nr, x86_nr) in [
            (arm64_sys::SYS_GETUID, x86_sys::SYS_GETUID),
            (arm64_sys::SYS_GETGID, x86_sys::SYS_GETGID),
            (arm64_sys::SYS_GETEUID, x86_sys::SYS_GETEUID),
            (arm64_sys::SYS_GETEGID, x86_sys::SYS_GETEGID),
        ] {
            assert_eq!(
                dispatch_syscall_arm64(arm_nr as usize, &mut ctx, &SyscallArgs::default()),
                SyscallOutcome::Return(0)
            );
            assert_eq!(
                dispatch_syscall_x86_64(x86_nr as usize, &mut ctx, &SyscallArgs::default()),
                SyscallOutcome::Return(0)
            );
        }
    }

    // Forked child process reports parent's tgid via getppid.
    {
        let mut child = env
            .tasks
            .fork_process(env.owner_ref(), ForkOptions::default(), &env.thread)
            .expect("fork child");
        let mut child_ctx = rvisor_kernel_sys::SyscallCtx {
            mm: &env.mm,
            tasks: &env.tasks,
            owner: &mut child.owner,
            thread_group: child.thread_group,
            address_space: env.as_handle,
            thread: &mut env.thread,
            deferred: &mut env.deferred,
            syscall_nr: 0,
            orig_arg0: 0,
            fp_restored: false,
            fp_xstate: None,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
            kernel: None,
        };
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_GETPPID as usize,
                &mut child_ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(u64::from(env.tgid))
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_GETTID as usize,
                &mut child_ctx,
                &SyscallArgs::default()
            ),
            SyscallOutcome::Return(u64::from(child.tid))
        );
        env.tasks.exit_task(child.owner, 0, &env.thread);
        let _ = env
            .tasks
            .reap_thread_group(child.thread_group, &env.thread, &mut env.deferred);
    }

    // 4. clock_getres: valid clocks (null & non-null res), invalid clock -> -EINVAL, bad ptr -> -EFAULT.
    {
        let res_ptr = rw_page + 0x400;
        let mut ctx = env.make_ctx();
        for clk in [CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME] {
            assert_eq!(
                dispatch_syscall_x86_64(
                    x86_sys::SYS_CLOCK_GETRES as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [clk as u64, res_ptr, 0, 0, 0, 0],
                    }
                ),
                SyscallOutcome::Return(0)
            );
            let ts = ctx.read_timespec(res_ptr).unwrap();
            assert_eq!(
                ts,
                Timespec {
                    tv_sec: 0,
                    tv_nsec: 1,
                }
            );
            // Null res pointer is valid.
            assert_eq!(
                dispatch_syscall_x86_64(
                    x86_sys::SYS_CLOCK_GETRES as usize,
                    &mut ctx,
                    &SyscallArgs {
                        args: [clk as u64, 0, 0, 0, 0, 0],
                    }
                ),
                SyscallOutcome::Return(0)
            );
        }
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_CLOCK_GETRES as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [999, res_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Invalid clock_id with NULL res must still return -EINVAL.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_CLOCK_GETRES as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [999, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_CLOCK_GETRES as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [CLOCK_MONOTONIC as u64, 0x2000, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
    }

    // 5. sigaltstack: query, configure, rollback on faulting old_ss, SS_ONSTACK & EPERM, disable.
    {
        let ss_in_ptr = rw_page + 0x500;
        let ss_out_ptr = rw_page + 0x540;
        let alt_sp = rw_page + PAGE_U64;
        let alt_size = PAGE_U64;
        let mut ctx = env.make_ctx();

        // Initial query returns SS_DISABLE.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, ss_out_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        let init_ss = ctx.read_sigaltstack(ss_out_ptr).unwrap();
        assert_eq!(init_ss.flags, SS_DISABLE);

        // Configure valid altstack; faulting old_ss must NOT mutate task altstack.
        ctx.write_sigaltstack(
            ss_in_ptr,
            SignalStack {
                sp: alt_sp,
                flags: 0,
                _pad: 0,
                size: alt_size,
            },
        )
        .unwrap();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [ss_in_ptr, 0x2000, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EFAULT)
        );
        assert_eq!(
            ctx.tasks.private_state(ctx.owner).signal_stack().flags,
            SS_DISABLE
        );

        // Succeed with valid old_ss pointer.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [ss_in_ptr, ss_out_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(ctx.read_sigaltstack(ss_out_ptr).unwrap().flags, SS_DISABLE);

        // Simulate running on the altstack -> query shows SS_ONSTACK, mutation returns -EPERM.
        ctx.tasks.general_regs_mut(ctx.owner).sp = alt_sp + alt_size / 2;
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [0, ss_out_ptr, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
        let active_ss = ctx.read_sigaltstack(ss_out_ptr).unwrap();
        assert_eq!(active_ss.sp, alt_sp);
        assert_eq!(active_ss.size, alt_size);
        assert_eq!(active_ss.flags, SS_ONSTACK);
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [ss_in_ptr, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EPERM)
        );

        // Move off altstack: too-small stack -> -ENOMEM, then SS_DISABLE succeeds.
        ctx.tasks.general_regs_mut(ctx.owner).sp = rw_page + 0x100;
        ctx.write_sigaltstack(
            ss_in_ptr,
            SignalStack {
                sp: alt_sp,
                flags: 0,
                _pad: 0,
                size: 128,
            },
        )
        .unwrap();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [ss_in_ptr, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::ENOMEM)
        );
        ctx.write_sigaltstack(
            ss_in_ptr,
            SignalStack {
                sp: 0,
                flags: SS_DISABLE,
                _pad: 0,
                size: 0,
            },
        )
        .unwrap();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_SIGALTSTACK as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [ss_in_ptr, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );
    }

    // 6. writev: multi-iovec scatter-gather to console, zero-len iovec, bad fd/iovcnt/overflow/partial fault.
    {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let cap_sink = Arc::clone(&captured);
        let _guard = common::install_console_sink(Arc::new(move |b| {
            cap_sink.lock().unwrap().extend_from_slice(b);
        }));

        let s1_addr = rw_page + 0x600;
        let s2_addr = rw_page + 0x620;
        let iov_addr = rw_page + 0x700;
        env.mm.copy_out(env.as_handle, s1_addr, b"hello ").unwrap();
        env.mm.copy_out(env.as_handle, s2_addr, b"world\n").unwrap();

        let mut iov_bytes = [0u8; 3 * 16];
        // iov[0]: "hello " (6)
        iov_bytes[0..8].copy_from_slice(&s1_addr.to_le_bytes());
        iov_bytes[8..16].copy_from_slice(&6u64.to_le_bytes());
        // iov[1]: null pointer with len 0 (must be skipped cleanly)
        iov_bytes[16..24].copy_from_slice(&0u64.to_le_bytes());
        iov_bytes[24..32].copy_from_slice(&0u64.to_le_bytes());
        // iov[2]: "world\n" (6)
        iov_bytes[32..40].copy_from_slice(&s2_addr.to_le_bytes());
        iov_bytes[40..48].copy_from_slice(&6u64.to_le_bytes());
        env.mm
            .copy_out(env.as_handle, iov_addr, &iov_bytes)
            .unwrap();

        let mut ctx = env.make_ctx();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, iov_addr, 3, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(12)
        );
        assert_eq!(&*captured.lock().unwrap(), b"hello world\n");

        // Bad fd -> -EBADF, negative/huge iovcnt -> -EINVAL, 0 iovcnt -> 0.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [3, iov_addr, 1, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EBADF)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [2, iov_addr, (-1i32) as u64, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [2, iov_addr, 1025, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // 64-bit vlen with low 32 bits == 1 must still be rejected with -EINVAL.
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [2, iov_addr, 0x1_0000_0001, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [2, 0, 0, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(0)
        );

        // Overflowing total iov_len -> -EINVAL.
        let mut bad_iov = [0u8; 32];
        bad_iov[0..8].copy_from_slice(&s1_addr.to_le_bytes());
        bad_iov[8..16].copy_from_slice(&(i64::MAX as u64).to_le_bytes());
        bad_iov[16..24].copy_from_slice(&s2_addr.to_le_bytes());
        bad_iov[24..32].copy_from_slice(&1u64.to_le_bytes());
        ctx.copy_out(iov_addr, &bad_iov).unwrap();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, iov_addr, 2, 0, 0, 0],
                }
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // Partial write: iov[0] valid ("hello "), iov[1] unmapped -> returns 6.
        let mut partial_iov = [0u8; 32];
        partial_iov[0..8].copy_from_slice(&s1_addr.to_le_bytes());
        partial_iov[8..16].copy_from_slice(&6u64.to_le_bytes());
        partial_iov[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
        partial_iov[24..32].copy_from_slice(&8u64.to_le_bytes());
        ctx.copy_out(iov_addr, &partial_iov).unwrap();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_WRITEV as usize,
                &mut ctx,
                &SyscallArgs {
                    args: [1, iov_addr, 2, 0, 0, 0],
                }
            ),
            SyscallOutcome::Return(6)
        );
    }

    env.teardown();
}

#[test]
fn x86_64_elf64_loader_maps_exec_pie_auxv_trampoline_and_rejects_arm64() {
    // 1. ET_EXEC x86-64 ELF64 binary.
    let env = TestKernelEnv::with_platform(X86_64StubPlatform::new());
    let exec_img = build_minimal_x86_64_elf(&[0x0f, 0x05, 0xc3], ET_EXEC, 0x0040_0000);
    let spec = ElfLoadSpec::new(&[b"/bin/x86_exec", b"--flag"], &[b"ARCH=x86_64"]);
    let loaded =
        load_static_elf64(&env.mm, &env.thread, env.as_handle, &exec_img, &spec).expect("ET_EXEC");

    assert_eq!(loaded.arch, ArchKind::X86_64);
    assert_eq!(loaded.load_bias, 0);
    assert_eq!(loaded.initial_sp % 16, 0);
    assert_eq!(
        loaded.entry_point,
        0x0040_0000 + (ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE) as u64
    );
    assert_eq!(loaded.initial_regs.pt.pc, loaded.entry_point);
    assert_eq!(loaded.initial_regs.pt.sp, loaded.initial_sp);

    let x86_regs = loaded.initial_x86_64_regs.expect("native x86_64 regs");
    assert_eq!(x86_regs.rip, loaded.entry_point);
    assert_eq!(x86_regs.rsp, loaded.initial_sp);
    assert_eq!(x86_regs.cs, USER_CS);
    assert_eq!(x86_regs.ss, USER_DS);
    assert_eq!(x86_regs.eflags, eflags::DEFAULT_USER_EFLAGS);
    assert_eq!(x86_regs.orig_rax, u64::MAX);

    // Verify Rule H2 x86-64 trampoline bytes are mapped at X86_64_LAYOUT.sigreturn_trampoline_addr.
    let mut tramp = [0u8; SIGRETURN_TRAMPOLINE_BYTES.len()];
    env.mm
        .copy_in(
            env.as_handle,
            X86_64_LAYOUT.sigreturn_trampoline_addr,
            &mut tramp,
        )
        .expect("read x86_64 trampoline");
    assert_eq!(tramp, SIGRETURN_TRAMPOLINE_BYTES);

    // Verify AT_PLATFORM == "x86_64\0", AT_PAGESZ == 4096, AT_ENTRY == entry_point in guest stack.
    let mut stack_buf = vec![0u8; loaded.stack_image.bytes.len()];
    env.mm
        .copy_in(env.as_handle, loaded.initial_sp, &mut stack_buf)
        .expect("read initial stack");
    let argc = u64::from_le_bytes(stack_buf[0..8].try_into().unwrap());
    assert_eq!(argc, 2);
    // Walk past argc + argv[0..2] + NULL + envp[0..1] + NULL to auxv.
    let mut off = 8 + (2 + 1) * 8 + (1 + 1) * 8;
    let mut found_platform = None;
    let mut found_pagesz = None;
    let mut found_entry = None;
    loop {
        let key = u64::from_le_bytes(stack_buf[off..off + 8].try_into().unwrap());
        let val = u64::from_le_bytes(stack_buf[off + 8..off + 16].try_into().unwrap());
        off += 16;
        if key == 0 {
            break;
        }
        match key {
            AT_PLATFORM => found_platform = Some(val),
            AT_PAGESZ => found_pagesz = Some(val),
            AT_ENTRY => found_entry = Some(val),
            _ => {}
        }
    }
    assert_eq!(found_pagesz, Some(PAGE_U64));
    assert_eq!(found_entry, Some(loaded.entry_point));
    let plat_ptr = found_platform.expect("AT_PLATFORM present");
    let mut plat_str = [0u8; 7];
    env.mm
        .copy_in(env.as_handle, plat_ptr, &mut plat_str)
        .unwrap();
    assert_eq!(&plat_str, b"x86_64\0");

    // Verify EM_AARCH64 binary is rejected on an x86-64 platform.
    let arm_img = common::build_minimal_arm64_elf(&[0xD400_0001], 0x0040_0100);
    let bad_as = env.mm.create_address_space(&env.thread).unwrap();
    let err = load_static_elf64(&env.mm, &env.thread, bad_as, &arm_img, &spec).unwrap_err();
    assert_eq!(
        err,
        ElfLoadError::Elf(ElfError::MachineMismatch {
            expected: EM_X86_64,
            actual: EM_AARCH64,
        })
    );
    env.mm.destroy_address_space(&env.thread, bad_as).unwrap();

    // 2. ET_DYN static PIE x86-64 ELF64 binary relocates to X86_64_LAYOUT.default_pie_base.
    let pie_as = env.mm.create_address_space(&env.thread).unwrap();
    let pie_img = build_minimal_x86_64_elf(&[0x0f, 0x05], ET_DYN, 0);
    let pie = load_static_elf64(&env.mm, &env.thread, pie_as, &pie_img, &spec).expect("ET_DYN PIE");
    assert_eq!(pie.arch, ArchKind::X86_64);
    assert_eq!(pie.load_bias, X86_64_LAYOUT.default_pie_base);
    assert_eq!(
        pie.entry_point,
        X86_64_LAYOUT.default_pie_base + (ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE) as u64
    );
    env.mm.destroy_address_space(&env.thread, pie_as).unwrap();

    env.teardown();

    // 3. Conversely, EM_X86_64 binary is rejected on an arm64 platform.
    let arm_env = TestKernelEnv::new_stub();
    let err_on_arm = load_static_elf64(
        &arm_env.mm,
        &arm_env.thread,
        arm_env.as_handle,
        &exec_img,
        &spec,
    )
    .unwrap_err();
    assert_eq!(
        err_on_arm,
        ElfLoadError::Elf(ElfError::MachineMismatch {
            expected: EM_AARCH64,
            actual: EM_X86_64,
        })
    );
    arm_env.teardown();
}

#[test]
fn x86_64_signal_delivery_redzone_trampoline_sigreturn_and_restart_matrix() {
    let mut env = TestKernelEnv::with_platform(X86_64StubPlatform::new());
    let stack_range = env
        .mm
        .map_stack(
            &env.thread,
            env.as_handle,
            X86_64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .expect("map x86_64 stack");
    let alt_stack_base = env
        .mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            4 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("map altstack");

    // 1. Install SIGUSR1 handler WITHOUT SA_RESTORER (must route to Rule H2 x86-64 trampoline).
    let handler_addr = 0x0000_0000_0040_2000u64;
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: handler_addr,
                flags: 0,
                restorer: 0,
                mask: SigSet::of(SIGTERM),
            }),
            &env.thread,
        )
        .expect("install SIGUSR1");

    // Populate guest stack red zone [rsp - 128 .. rsp) with sentinel bytes.
    let orig_rsp = stack_range.end().unwrap() - 0x400;
    let redzone_sentinel = [0xA5u8; 128];
    env.mm
        .copy_out(env.as_handle, orig_rsp - 128, &redzone_sentinel)
        .expect("write redzone sentinel");

    let mut pre_regs = X86_64::init_user_regs(0x0040_1000, orig_rsp);
    pre_regs.rax = 0xDEAD_BEEF_1122_3344;
    pre_regs.rbx = 0x1111_2222_3333_4444;
    pre_regs.r12 = 0x5555_6666_7777_8888;
    pre_regs.r15 = 0x9999_aaaa_bbbb_cccc;
    pre_regs.fs_base = 0x0000_7efe_0012_3400;
    pre_regs.gs_base = 0x0000_7efe_0056_7800;
    pre_regs.eflags = eflags::DEFAULT_USER_EFLAGS | eflags::DF | eflags::ZF;

    let mut pre_fp = X86_64FpState::default_user();
    pre_fp.xmm_space[0] = [0x1111_0000_2222_0000, 0x3333_0000_4444_0000];
    pre_fp.xmm_space[7] = [0xaaaa_bbbb_cccc_dddd, 0x0102_0304_0506_0708];
    pre_fp.xmm_space[15] = [0xfedc_ba98_7654_3210, 0x1337_c0de_cafe_babe];
    pre_fp.mxcsr = 0x1f80;
    store_x86_64_regs(&env.tasks, env.owner.as_mut().unwrap(), pre_regs, pre_fp);

    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();

    let delivery = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        None,
    );
    let layout = match delivery {
        SignalDeliveryResult::DeliveredHandler { signo, layout } => {
            assert_eq!(signo, SIGUSR1);
            layout
        }
        other => panic!("expected DeliveredHandler, got {other:?}"),
    };

    // Verify Rule H2 trampoline, ABI alignment, DF cleared, red zone preserved, clean handler FP.
    assert_eq!(
        layout.restorer_addr,
        X86_64_LAYOUT.sigreturn_trampoline_addr
    );
    assert_eq!((layout.frame_addr + 8) % 16, 0);
    assert!(
        layout.frame_addr + layout.frame_size as u64 <= orig_rsp - 128,
        "frame must sit strictly below 128-byte x86-64 red zone"
    );
    let mut redzone_after = [0u8; 128];
    env.mm
        .copy_in(env.as_handle, orig_rsp - 128, &mut redzone_after)
        .unwrap();
    assert_eq!(redzone_after, redzone_sentinel);

    let (handler_regs, handler_fp) = load_x86_64_regs(&env.tasks, env.owner_ref());
    assert_eq!(handler_regs.rip, handler_addr);
    assert_eq!(handler_regs.rsp, layout.frame_addr);
    assert_eq!(handler_regs.rdi, SIGUSR1 as u64);
    assert_eq!(handler_regs.rsi, layout.info_addr);
    assert_eq!(handler_regs.rdx, layout.ucontext_addr);
    assert_eq!(
        handler_regs.eflags & eflags::DF,
        0,
        "DF must be cleared on handler entry"
    );
    assert_eq!(handler_regs.fs_base, pre_regs.fs_base);
    assert_eq!(handler_fp, X86_64FpState::default_user());

    // Simulate handler modifying eflags in ucontext to try setting privileged IOPL|VM bits
    // and then executing `ret` (which advances rsp from frame_addr to ucontext_addr) -> rt_sigreturn.
    let mut uc_eflags_bytes = [0u8; 8];
    let eflags_guest_addr = layout.ucontext_addr + 40 + 136; // uc_mcontext (40) + eflags (136)
    env.mm
        .copy_in(env.as_handle, eflags_guest_addr, &mut uc_eflags_bytes)
        .unwrap();
    let tampered_eflags =
        u64::from_le_bytes(uc_eflags_bytes) | eflags::IOPL | eflags::VM | eflags::NT;
    env.mm
        .copy_out(
            env.as_handle,
            eflags_guest_addr,
            &tampered_eflags.to_le_bytes(),
        )
        .unwrap();

    let mut clobbered = handler_regs;
    clobbered.rax = 0xBAD0_BAD0;
    clobbered.rbx = 0xBAD1_BAD1;
    clobbered.r12 = 0xBAD2_BAD2;
    clobbered.rsp = layout.ucontext_addr; // post-`ret` rsp
    let mut clobbered_fp = X86_64FpState::default_user();
    clobbered_fp.xmm_space[0] = [u64::MAX, u64::MAX];
    clobbered_fp.xmm_space[15] = [0x9999, 0x8888];
    store_x86_64_regs(
        &env.tasks,
        env.owner.as_mut().unwrap(),
        clobbered,
        clobbered_fp,
    );

    {
        let mut ctx = env.make_ctx();
        let outcome = dispatch_syscall_x86_64(
            x86_sys::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
        assert_eq!(outcome, SyscallOutcome::NoWriteReturn);
        assert!(ctx.fp_restored);
    }

    let (restored, restored_fp) = load_x86_64_regs(&env.tasks, env.owner_ref());
    assert_eq!(restored.rax, pre_regs.rax, "rax must be preserved verbatim");
    assert_eq!(restored.rbx, pre_regs.rbx);
    assert_eq!(restored.r12, pre_regs.r12);
    assert_eq!(restored.r15, pre_regs.r15);
    assert_eq!(restored.rip, pre_regs.rip);
    assert_eq!(restored.rsp, pre_regs.rsp);
    assert_eq!(restored.fs_base, pre_regs.fs_base);
    assert_eq!(restored.gs_base, pre_regs.gs_base);
    assert_eq!(restored.cs, USER_CS);
    assert_eq!(restored.ss, USER_DS);
    assert_eq!(
        restored.eflags & (eflags::IOPL | eflags::VM | eflags::NT),
        0,
        "privileged rflags bits must be stripped"
    );
    assert_eq!(
        restored.eflags & (eflags::IF | eflags::FIXED),
        eflags::IF | eflags::FIXED
    );
    assert_eq!(restored_fp.xmm_space[0], pre_fp.xmm_space[0]);
    assert_eq!(restored_fp.xmm_space[7], pre_fp.xmm_space[7]);
    assert_eq!(restored_fp.xmm_space[15], pre_fp.xmm_space[15]);

    // 2. Corrupt _fpstate extended_size (DoS attempt) -> forces SIGSEGV without mutating regs or fp_restored.
    let fpstate_ptr_addr = layout.ucontext_addr + 40 + 184;
    let mut fp_ptr_bytes = [0u8; 8];
    env.mm
        .copy_in(env.as_handle, fpstate_ptr_addr, &mut fp_ptr_bytes)
        .unwrap();
    let fp_ptr = u64::from_le_bytes(fp_ptr_bytes);
    let bad_sw = FpxSwBytes {
        magic1: FP_XSTATE_MAGIC1,
        extended_size: u32::MAX,
        xfeatures: 3,
        xstate_size: u32::MAX - FP_XSTATE_MAGIC2_SIZE as u32,
        padding: [0; 7],
    };
    env.mm
        .copy_out(
            env.as_handle,
            fp_ptr + FP_SW_FRAME_OFFSET as u64,
            &bad_sw.to_le_bytes(),
        )
        .unwrap();
    store_x86_64_general_regs(&env.tasks, env.owner.as_mut().unwrap(), clobbered);
    {
        let mut ctx = env.make_ctx();
        let outcome = dispatch_syscall_x86_64(
            x86_sys::SYS_RT_SIGRETURN as usize,
            &mut ctx,
            &SyscallArgs::default(),
        );
        assert_eq!(outcome, SyscallOutcome::NoWriteReturn);
        assert!(
            !ctx.fp_restored,
            "faulting rt_sigreturn must not mark fp_restored"
        );
    }
    assert!(
        env.tasks
            .pending_signals(env.owner_ref(), &env.thread)
            .contains(SIGSEGV)
    );
    // Drain forced SIGSEGV before next subtest.
    let _ = env
        .tasks
        .dequeue_deliverable_signal(env.owner_ref(), &env.thread);

    // 3. SA_ONSTACK + SA_RESTORER delivery places frame on altstack with action.restorer.
    env.tasks
        .sigaltstack(
            env.owner.as_mut().unwrap(),
            Some(SignalStack {
                sp: alt_stack_base,
                flags: 0,
                _pad: 0,
                size: 4 * PAGE_U64,
            }),
            orig_rsp,
        )
        .unwrap();
    let custom_restorer = 0x0000_0000_0040_3333u64;
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: handler_addr,
                flags: SA_ONSTACK | SA_RESTORER | SA_RESTART,
                restorer: custom_restorer,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();

    // Test x86-64 syscall restart (2-byte rip rewind, rax = orig_rax) across SA_RESTART delivery.
    let mut syscall_regs = X86_64::init_user_regs(0x0040_5002, orig_rsp);
    syscall_regs.orig_rax = x86_sys::SYS_NANOSLEEP;
    syscall_regs.rax = (-512i64) as u64;
    store_x86_64_general_regs(&env.tasks, env.owner.as_mut().unwrap(), syscall_regs);
    env.tasks
        .queue_task_signal(env.task, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();

    let delivery2 = deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        Some(RestartKind::Sys),
    );
    let layout2 = match delivery2 {
        SignalDeliveryResult::DeliveredHandler { layout, .. } => layout,
        other => panic!("expected DeliveredHandler, got {other:?}"),
    };
    assert!(layout2.on_altstack);
    assert_eq!(layout2.restorer_addr, custom_restorer);
    assert!(
        layout2.frame_addr >= alt_stack_base && layout2.frame_addr < alt_stack_base + 4 * PAGE_U64
    );

    // Check saved rip in ucontext was rewound by 2 bytes (0x40_5000) and saved rax == orig_rax.
    let mut saved_rax = [0u8; 8];
    let mut saved_rip = [0u8; 8];
    env.mm
        .copy_in(
            env.as_handle,
            layout2.ucontext_addr + 40 + 104,
            &mut saved_rax,
        )
        .unwrap();
    env.mm
        .copy_in(
            env.as_handle,
            layout2.ucontext_addr + 40 + 128,
            &mut saved_rip,
        )
        .unwrap();
    assert_eq!(u64::from_le_bytes(saved_rax), x86_sys::SYS_NANOSLEEP);
    assert_eq!(u64::from_le_bytes(saved_rip), 0x0040_5000);

    // Verify direct arm_syscall_restart_for_arch(X86_64) rewinds rip by 2 and restores rax = orig_rax.
    let mut stw_regs = X86_64::init_user_regs(0x0040_6002, orig_rsp);
    stw_regs.orig_rax = x86_sys::SYS_NANOSLEEP;
    stw_regs.rax = 0;
    store_x86_64_general_regs(&env.tasks, env.owner.as_mut().unwrap(), stw_regs);
    arm_syscall_restart_for_arch(
        ArchKind::X86_64,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        RestartKind::StopTheWorld,
    );
    let rewound = load_x86_64_general_regs(&env.tasks, env.owner_ref());
    assert_eq!(rewound.rip, 0x0040_6000);
    assert_eq!(rewound.rax, x86_sys::SYS_NANOSLEEP);
    assert_eq!(
        env.tasks.restart_record(env.owner_ref()).pinned_aux,
        0x0040_6002
    );
    assert_eq!(
        env.tasks.restart_record(env.owner_ref()).syscall_nr,
        x86_sys::SYS_NANOSLEEP
    );

    // Keep unused XSTATE_MIN_SIZE imported check clean.
    assert_eq!(XSTATE_MIN_SIZE, 576);

    env.teardown();
}

#[test]
fn x86_64_run_loop_lazy_fp_sync_and_hooks() {
    let plat = X86_64StubPlatform::new();
    let mut env = TestKernelEnv::with_platform(Arc::clone(&plat));
    let stack_range = env
        .mm
        .map_stack(
            &env.thread,
            env.as_handle,
            X86_64_LAYOUT.default_stack_top,
            DEFAULT_STACK_SIZE,
        )
        .expect("map x86_64 stack");

    let handler_rip = 0x0000_0000_0040_9000u64;
    env.tasks
        .sigaction(
            env.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: handler_rip,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &env.thread,
        )
        .unwrap();

    let start_rsp = stack_range.end().unwrap() - 0x200;
    let init_regs = X86_64::init_user_regs(0x0040_1000, start_rsp);
    store_x86_64_general_regs(&env.tasks, env.owner.as_mut().unwrap(), init_regs);

    let pspace = env.mm.platform_space(env.as_handle).unwrap();
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: common::next_vcpu_id(),
            cpu_features: Default::default(),
        })
        .unwrap();

    let live_xmm = [0x1234_5678_9abc_def0u64, 0x0fed_cba9_8765_4321u64];
    let tasks_for_step = Arc::clone(&env.tasks);
    let task_h = env.task;
    let q_for_step = Arc::clone(&env.quiescence);

    // Step 1: Guest modifies XMM3 in live vCPU FP state, queues SIGUSR1, exits via getpid syscall.
    plat.push_step(vcpu, move |regs, fp_bytes| {
        let mut fp = X86_64FpState::from_le_bytes(fp_bytes);
        assert_eq!(fp, X86_64FpState::default_user());
        fp.xmm_space[3] = live_xmm;
        *fp_bytes = fp.to_le_bytes();

        let t = q_for_step.register();
        tasks_for_step
            .queue_task_signal(task_h, SIGUSR1, SigInfo::default(), &t)
            .unwrap();

        regs.orig_rax = x86_sys::SYS_GETPID;
        regs.rax = x86_sys::SYS_GETPID;
        regs.rip = 0x0040_1002;
        Exit::Syscall
    });

    // Step 2: Signal handler entered! Verify clean default FP on vCPU, clobber XMM3, pop pretcode & invoke rt_sigreturn.
    plat.push_step(vcpu, move |regs, fp_bytes| {
        assert_eq!(regs.rip, handler_rip);
        assert_eq!(regs.rdi, SIGUSR1 as u64);
        let fp = X86_64FpState::from_le_bytes(fp_bytes);
        assert_eq!(
            fp,
            X86_64FpState::default_user(),
            "handler must enter with clean default x86-64 FP state"
        );
        let mut dirty = fp;
        dirty.xmm_space[3] = [0xBAD, 0xBAD];
        *fp_bytes = dirty.to_le_bytes();

        // Simulate `ret` popping pretcode -> trampoline executing `mov $15, %rax; syscall`.
        regs.rsp += 8;
        regs.rip = X86_64_LAYOUT.sigreturn_trampoline_addr + 9;
        regs.orig_rax = x86_sys::SYS_RT_SIGRETURN;
        regs.rax = x86_sys::SYS_RT_SIGRETURN;
        Exit::Syscall
    });

    // Step 3: Back in main code after rt_sigreturn! Verify XMM3 restored on live vCPU, then exit_group(0).
    let expected_pid = env.tgid as u64;
    plat.push_step(vcpu, move |regs, fp_bytes| {
        assert_eq!(regs.rip, 0x0040_1002);
        assert_eq!(
            regs.rax, expected_pid,
            "rax from getpid must survive signal + rt_sigreturn"
        );
        let fp = X86_64FpState::from_le_bytes(fp_bytes);
        assert_eq!(
            fp.xmm_space[3], live_xmm,
            "live vCPU XMM3 must be restored by rt_sigreturn"
        );
        regs.orig_rax = x86_sys::SYS_EXIT_GROUP;
        regs.rax = x86_sys::SYS_EXIT_GROUP;
        regs.rdi = 0;
        regs.rip = 0x0040_1010;
        Exit::Syscall
    });

    #[derive(Default)]
    struct X86Hooks {
        syscalls: Vec<u64>,
        delivered_signos: Vec<(i32, u64)>,
    }

    impl RunLoopHooks for X86Hooks {
        fn on_x86_64_syscall_enter(
            &mut self,
            nr: u64,
            _args: &SyscallArgs,
            _regs: &X86_64Regs,
            _bypass_seccomp: bool,
        ) {
            self.syscalls.push(nr);
        }

        fn on_x86_64_signal_delivered(
            &mut self,
            signo: i32,
            layout: &SignalFrameLayout,
            _handler_regs: &X86_64Regs,
        ) {
            self.delivered_signos.push((signo, layout.restorer_addr));
        }
    }

    let mut hooks = X86Hooks::default();
    let owner = env.owner.take().unwrap();
    let outcome = run_task_loop_with_hooks(
        plat.as_ref(),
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
    env.owner = Some(outcome.owner);

    assert_eq!(outcome.exit, TaskExit::GroupExited(0));
    assert_eq!(
        hooks.syscalls,
        vec![
            x86_sys::SYS_GETPID,
            x86_sys::SYS_RT_SIGRETURN,
            x86_sys::SYS_EXIT_GROUP,
        ]
    );
    assert_eq!(
        hooks.delivered_signos,
        vec![(SIGUSR1, X86_64_LAYOUT.sigreturn_trampoline_addr)]
    );
    assert_eq!(plat.read_fp(vcpu).xmm_space[3], live_xmm);
    assert_eq!(
        load_x86_64_fp_state(&env.tasks, env.owner_ref()).xmm_space[3],
        live_xmm
    );

    plat.destroy_vcpu(vcpu).unwrap();
    env.teardown();

    // Verify `arch_prctl` explicitly returns `-ENOSYS` if invoked on an arm64 GuestMm.
    let mut arm_env = TestKernelEnv::new_stub();
    {
        let mut arm_ctx = arm_env.make_ctx();
        assert_eq!(
            dispatch_syscall_x86_64(
                x86_sys::SYS_ARCH_PRCTL as usize,
                &mut arm_ctx,
                &SyscallArgs {
                    args: [x86_prctl::ARCH_SET_FS, 0x0010_0000, 0, 0, 0, 0],
                },
            ),
            SyscallOutcome::Error(Errno::ENOSYS)
        );
    }
    arm_env.teardown();
}
