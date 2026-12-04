use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, Ordering};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use rvisor_kernel_abi::signal::SIGTRAP;
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::x86_64::{PAGE_SIZE, USER_CS, USER_DS, USER32_CS, eflags};
use rvisor_kernel_core::{
    Access, DirtyRange, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::LinuxHost;
use crate::host::BackingRegistry;

use super::super::sys::{
    EAGAIN, EINTR, EIO, KVM_EXIT_INTR, KVM_EXIT_IO, KVM_RUN, kvm_ioctl, last_errno, syscall,
};
use super::memslots::{BackingSlot, MemSlots};
use super::sys_ram::{
    DR6_FIXED_1, DR7_FIXED_1, KVM_VCPUEVENT_VALID_SHADOW, LSTAR_CLOBBER_START, LSTAR_OUT_OFF,
    LSTAR_SWAPGS_EXIT_OFF, LSTAR_VA, MSR_KERNEL_GS_BASE, PAGE_SIZE_USIZE, PORT_SYSCALL, SYS_IOCTL,
    VCPU_SCRATCH_OFFSET, read_u64_le, user_data_segment, vcpu_scratch_va, write_u64_le,
};
use super::uapi::{
    KVM_GET_DEBUGREGS, KVM_GET_VCPU_EVENTS, KVM_SET_DEBUGREGS, KVM_SET_VCPU_EVENTS,
    KVM_SYNC_X86_REGS, KVM_SYNC_X86_SREGS, KvmDebugregs, KvmVcpuEvents,
};
use super::vcpu::{Vcpu, sanitize_user_rflags, user_regs_to_kvm_regs};
use super::vcpu_ops::TRAP_TRACE;
use super::{KvmDirtyMode, KvmPlatform};

/// Keeps `SIGCHLD` blocked on this thread. The spawner threads of the ptrace and systrap
/// backends hold every signal blocked, so the exit of one of their stub children can leave
/// a `SIGCHLD` pending for the process, and that interrupts a `KVM_RUN` on a thread that has
/// it open. A test whose run has to reach its exit undisturbed holds this.
struct SigchldBlocked(u64);

impl SigchldBlocked {
    fn new() -> Self {
        use rvisor_kernel_abi::signal::{SIG_BLOCK, SIGCHLD};
        let mut old = 0;
        crate::sys::rt_sigprocmask(SIG_BLOCK, Some(&(1 << (SIGCHLD - 1))), Some(&mut old))
            .expect("block SIGCHLD");
        Self(old)
    }
}

impl Drop for SigchldBlocked {
    fn drop(&mut self) {
        use rvisor_kernel_abi::signal::SIG_SETMASK;
        let _ = crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&self.0), None);
    }
}

#[test]
fn reclaim_released_slots_retains_slot_when_kvm_unregister_fails() {
    let registry = BackingRegistry::new();
    let has_deferred = Arc::new(AtomicBool::new(false));
    let mut ms = MemSlots::new(64, true, true, Arc::clone(&has_deferred));

    let slot_id = 7u32;
    let region = RegionId(42);
    let gpa_base = 0x1_0000_0000u64;
    let owned_hva = 0x7f00_0000_0000usize;
    let len = 4 * PAGE_SIZE_USIZE;
    ms.slots.push(BackingSlot {
        slot_id,
        region,
        gpa_base,
        owned_hva,
        len,
        writable: true,
        dirty_logged: true,
        mapped_pages: 0,
        _fd_guard: None,
    });
    ms.region_to_slot.insert(region, 0);
    ms.slot_id_to_idx.insert(slot_id, 0);

    // First pass: KVM refuses to delete the memslot. Must NOT unmap or recycle slot_id/GPA.
    let mut unmapped = Vec::new();
    ms.reclaim_released_slots_with(
        &registry,
        |_| Err(PlatformError::Backend(EIO)),
        |hva, l| unmapped.push((hva, l)),
    );
    assert!(unmapped.is_empty(), "HVA must not be unmapped on KVM error");
    assert_eq!(ms.slots.len(), 1);
    assert_eq!(ms.region_to_slot.get(&region), Some(&0));
    assert_eq!(ms.slot_id_to_idx.get(&slot_id), Some(&0));
    assert!(ms.free_slot_ids.is_empty());
    assert!(ms.deferred_free_slot_ids.is_empty());
    assert!(!has_deferred.load(Ordering::Acquire));
    assert!(ms.free_gpa_ranges.is_empty());

    // Second pass: KVM accepts the delete. Slot is unmapped and slot_id/GPA are recycled.
    ms.reclaim_released_slots_with(&registry, |_| Ok(()), |hva, l| unmapped.push((hva, l)));
    assert_eq!(unmapped, vec![(owned_hva, len)]);
    assert!(ms.slots.is_empty());
    assert!(ms.region_to_slot.is_empty());
    assert!(ms.slot_id_to_idx.is_empty());
    assert!(ms.free_slot_ids.is_empty());
    assert_eq!(ms.deferred_free_slot_ids, vec![slot_id]);
    assert!(has_deferred.load(Ordering::Acquire));
    assert_eq!(ms.free_gpa_ranges, vec![(gpa_base, len as u64)]);
}

#[test]
fn dirty_ring_unknown_reports_all_dirty_logged_slots_and_clears_on_disable() {
    let host = LinuxHost::new();
    let kvm =
        match KvmPlatform::with_registry_and_dirty_mode(host.registry(), KvmDirtyMode::DirtyRing) {
            Ok(p) => p,
            Err(PlatformError::Unsupported) => return,
            Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
        };

    let reg_a = host.alloc_backing(4 * PAGE_SIZE_USIZE).expect("alloc a");
    let reg_b = host.alloc_backing(2 * PAGE_SIZE_USIZE).expect("alloc b");
    let space = kvm.new_address_space().expect("new_address_space");
    kvm.map(
        space,
        GuestRange::new(0x0040_0000, 4 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_a.id,
            offset: 0,
            len: 4 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map a");
    kvm.map(
        space,
        GuestRange::new(0x0080_0000, 2 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_b.id,
            offset: 0,
            len: 2 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map b");

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");
    assert!(
        kvm.take_dirty()
            .expect("initial take_dirty")
            .ranges
            .is_empty()
    );

    kvm.dirty_ring_unknown.store(true, Ordering::Release);
    let mut ranges = kvm.take_dirty().expect("take_dirty after unknown").ranges;
    ranges.sort_by_key(|r| (r.region.0, r.page_offset));
    let mut expected = vec![
        DirtyRange {
            region: reg_a.id,
            page_offset: 0,
            page_count: 4,
        },
        DirtyRange {
            region: reg_b.id,
            page_offset: 0,
            page_count: 2,
        },
    ];
    expected.sort_by_key(|r| (r.region.0, r.page_offset));
    assert_eq!(ranges, expected);
    assert!(
        kvm.take_dirty()
            .expect("take_dirty after flag cleared")
            .ranges
            .is_empty()
    );

    // An entry for a region the every-page report does not cover is kept;
    // one for a covered region is not reported twice.
    let stray = RegionId(reg_b.id.0 + 1000);
    kvm.dirty_ring_unknown.store(true, Ordering::Release);
    kvm.pending_dirty
        .lock()
        .unwrap()
        .extend([(stray, 7), (reg_a.id, 1)]);
    let ranges = kvm
        .take_dirty()
        .expect("take_dirty with a stray pending entry")
        .ranges;
    assert_eq!(ranges.len(), 3);
    assert!(ranges.contains(&DirtyRange {
        region: stray,
        page_offset: 7,
        page_count: 1,
    }));
    assert_eq!(ranges.iter().filter(|r| r.region == reg_a.id).count(), 1);

    kvm.dirty_ring_unknown.store(true, Ordering::Release);
    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true) second window");
    assert!(
        kvm.take_dirty()
            .expect("take_dirty in new window")
            .ranges
            .is_empty()
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false) final");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(reg_b.id).expect("release b");
    host.release_region(reg_a.id).expect("release a");
}

const KVM_EXIT_DEBUG: u32 = 4;
const KVM_SET_GUEST_DEBUG: c_long = 0x4048_ae9b;
const KVM_GUESTDBG_ENABLE: u32 = 0x0000_0001;
const KVM_GUESTDBG_SINGLESTEP: u32 = 0x0000_0002;
const KVM_GUESTDBG_USE_HW_BP: u32 = 0x0002_0000;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmGuestDebug {
    control: u32,
    pad: u32,
    debugreg: [u64; 8],
}

const _: () = assert!(core::mem::size_of::<KvmGuestDebug>() == 72);

const EXPECTED_LSTAR_OFFSETS: &[u64] = &[
    0x00, // swapgs
    0x03, // mov gs:[0x00], rax
    0x0c, // mov gs:[0x08], rcx
    0x15, // mov gs:[0x10], rdx
    0x1e, // mov gs:[0x28], ds
    0x26, // mov gs:[0x2a], es
    0x2e, // mov gs:[0x2c], fs
    0x36, // mov gs:[0x2e], gs
    0x3e, // mov ecx, MSR_FS_BASE
    0x43, // rdmsr
    0x45, // mov gs:[0x18], eax
    0x4d, // mov gs:[0x1c], edx
    0x55, // mov ecx, MSR_KERNEL_GS_BASE
    0x5a, // rdmsr
    0x5c, // mov gs:[0x20], eax
    0x64, // mov gs:[0x24], edx
    0x6c, // mov rax, gs:[0x00]
    0x75, // mov rcx, gs:[0x08]
    0x7e, // mov rdx, gs:[0x10]
    0x87, // swapgs
    0x8a, // out 0x80, al
];

fn set_guest_debug(vcpu: &Vcpu, dbg: &KvmGuestDebug) {
    kvm_ioctl(
        vcpu.fd.as_raw_fd(),
        KVM_SET_GUEST_DEBUG,
        (&raw const *dbg) as c_long,
    )
    .expect("KVM_SET_GUEST_DEBUG");
}

fn run_vcpu_until_exit(vcpu: &Vcpu, has_sync_regs: bool, load_initial: bool) -> u32 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    for _ in 0..4096 {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for KVM_RUN debug exit"
        );
        if has_sync_regs && !load_initial {
            // SAFETY: Caller verified `has_sync_regs` and holds `vcpu.exec`.
            unsafe {
                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                vcpu.set_dirty_regs(0);
            }
        }
        // SAFETY: `vcpu.fd` is a live KVM vCPU fd and caller holds `vcpu.exec`.
        let rc = unsafe {
            syscall(
                SYS_IOCTL,
                vcpu.fd.as_raw_fd() as c_long,
                KVM_RUN,
                0 as c_long,
            )
        };
        if rc < 0 {
            let err = last_errno();
            if err == EINTR || err == EAGAIN {
                continue;
            }
            panic!("KVM_RUN failed with errno {err}");
        }
        let reason = vcpu.exit_reason();
        if reason == KVM_EXIT_INTR {
            continue;
        }
        return reason;
    }
    panic!("exceeded KVM_RUN retry limit waiting for debug exit");
}

fn emit_mov_rip_rel_store(code: &mut Vec<u8>, code_va: u64, target_va: u64, reg: u8) {
    let rex = if reg >= 8 { 0x4cu8 } else { 0x48u8 };
    let modrm = ((reg & 7) << 3) | 5;
    let next_rip = code_va + (code.len() + 7) as u64;
    let disp = i32::try_from(target_va as i64 - next_rip as i64).expect("disp32 range");
    code.push(rex);
    code.push(0x89);
    code.push(modrm);
    code.extend_from_slice(&disp.to_le_bytes());
}

struct LstarBoundaryGuest {
    backing: HostRegion,
    space: SpaceId,
    vcpu_id: VcpuId,
    tls_fs_va: u64,
    tls_gs_va: u64,
    fs_sentinel: u64,
    gs_sentinel: u64,
    expected_rax: u64,
    syscall_ret_val: u64,
    post_syscall_rip: u64,
    expected_eflags: u64,
    init_regs: Regs,
}

impl LstarBoundaryGuest {
    fn setup(kvm: &KvmPlatform, host: &LinuxHost) -> Self {
        let backing = host.alloc_backing(5 * PAGE_SIZE_USIZE).expect("alloc");
        let code_va = 0x0000_0001_0040_0000u64;
        let result_va = 0x0000_0001_0040_1000u64;
        let tls_fs_va = 0x0000_0002_0050_0000u64;
        let tls_gs_va = 0x0000_0003_0060_0000u64;
        let stack_va = 0x0000_0004_0070_0000u64;

        let fs_sentinel = 0xa1b2_c3d4_e5f6_0718u64;
        let gs_sentinel = 0x9988_7766_5544_3322u64;
        // SAFETY: `backing.base` owns 5 writable pages and no vCPU is running yet.
        unsafe {
            write_u64_le(backing.base, 2 * PAGE_SIZE_USIZE, fs_sentinel);
            write_u64_le(backing.base, 3 * PAGE_SIZE_USIZE, gs_sentinel);
        }

        let expected_rax = 0x1111_2222_3333_0027u64;
        let syscall_ret_val = 0x55aa_66bb_77cc_88ddu64;

        // Guest code: load ds = USER_CS, es = USER32_CS, rax = expected_rax; syscall #1;
        // then snapshot all 16 GPRs + rflags + fs:[0] + gs:[0] + ds/es/fs/gs into result_va
        // and execute syscall #2 (rax = 60, rdi = 0x42).
        let mut code = Vec::new();
        code.extend_from_slice(&[0x66, 0xb8, USER_CS as u8, 0x00]); // mov ax, USER_CS
        code.extend_from_slice(&[0x8e, 0xd8]); // mov ds, ax
        code.extend_from_slice(&[0x66, 0xb8, USER32_CS as u8, 0x00]); // mov ax, USER32_CS
        code.extend_from_slice(&[0x8e, 0xc0]); // mov es, ax
        code.extend_from_slice(&[0x48, 0xb8]); // movabs rax, expected_rax
        code.extend_from_slice(&expected_rax.to_le_bytes());
        code.extend_from_slice(&[0x0f, 0x05]); // syscall #1
        let post_syscall_rip = code_va + code.len() as u64;

        // Slots 0..16: rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8..r15 (hardware encoding order).
        for reg in 0u8..16 {
            emit_mov_rip_rel_store(&mut code, code_va, result_va + u64::from(reg) * 8, reg);
        }
        // Slot 16: rflags via pushfq; pop rax.
        code.extend_from_slice(&[0x9c, 0x58]);
        emit_mov_rip_rel_store(&mut code, code_va, result_va + 16 * 8, 0);
        // Slot 17: fs:[0].
        code.extend_from_slice(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]);
        emit_mov_rip_rel_store(&mut code, code_va, result_va + 17 * 8, 0);
        // Slot 18: gs:[0].
        code.extend_from_slice(&[0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00]);
        emit_mov_rip_rel_store(&mut code, code_va, result_va + 18 * 8, 0);
        // Slots 19..23: ds, es, fs, gs.
        for (idx, modrm) in [(19u64, 0xd8u8), (20, 0xc0), (21, 0xe0), (22, 0xe8)] {
            code.extend_from_slice(&[0x31, 0xc0, 0x66, 0x8c, modrm]);
            emit_mov_rip_rel_store(&mut code, code_va, result_va + idx * 8, 0);
        }
        // Second syscall through the normal PORT_SYSCALL path.
        code.extend_from_slice(&[0xb8, 60, 0, 0, 0]); // mov eax, 60
        code.extend_from_slice(&[0xbf, 0x42, 0, 0, 0]); // mov edi, 0x42
        code.extend_from_slice(&[0x0f, 0x05]); // syscall #2

        assert!(code.len() <= PAGE_SIZE_USIZE);
        // SAFETY: `backing.base` owns `5 * PAGE_SIZE_USIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
        }

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        for (i, (va, prot)) in [
            (code_va, Prot::READ.union(Prot::EXEC)),
            (result_va, Prot::READ.union(Prot::WRITE)),
            (tls_fs_va, Prot::READ.union(Prot::WRITE)),
            (tls_gs_va, Prot::READ.union(Prot::WRITE)),
            (stack_va, Prot::READ.union(Prot::WRITE)),
        ]
        .into_iter()
        .enumerate()
        {
            kvm.map(
                space,
                GuestRange::new(va, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: backing.id,
                    offset: (i as u64) * PAGE_SIZE,
                    len: PAGE_SIZE,
                }),
                prot,
            )
            .expect("map");
        }

        let expected_eflags = eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::ZF | eflags::OF;
        let init_regs = Regs {
            rax: 0x0101_0101_0101_0101,
            rbx: 0x0202_0202_0202_0202,
            rcx: 0x0303_0303_0303_0303,
            rdx: 0x0404_0404_0404_0404,
            rsi: 0x0505_0505_0505_0505,
            rdi: 0x0606_0606_0606_0606,
            rbp: 0x0707_0707_0707_0707,
            rsp: stack_va + PAGE_SIZE - 16,
            r8: 0x0808_0808_0808_0808,
            r9: 0x0909_0909_0909_0909,
            r10: 0x0a0a_0a0a_0a0a_0a0a,
            r11: 0x0b0b_0b0b_0b0b_0b0b,
            r12: 0x0c0c_0c0c_0c0c_0c0c,
            r13: 0x0d0d_0d0d_0d0d_0d0d,
            r14: 0x0e0e_0e0e_0e0e_0e0e,
            r15: 0x0f0f_0f0f_0f0f_0f0f,
            orig_rax: u64::MAX,
            rip: code_va,
            cs: USER_CS,
            eflags: expected_eflags,
            ss: USER_DS,
            fs_base: tls_fs_va,
            gs_base: tls_gs_va,
            ds: USER_DS,
            es: USER_DS,
            fs: 0,
            gs: 0,
        };

        Self {
            backing,
            space,
            vcpu_id,
            tls_fs_va,
            tls_gs_va,
            fs_sentinel,
            gs_sentinel,
            expected_rax,
            syscall_ret_val,
            post_syscall_rip,
            expected_eflags,
            init_regs,
        }
    }

    fn clear_result_page(&self) {
        // SAFETY: `[backing.base + PAGE_SIZE_USIZE .. +2*PAGE_SIZE_USIZE)` is the result page.
        unsafe {
            core::ptr::write_bytes(
                (self.backing.base + PAGE_SIZE_USIZE) as *mut u8,
                0,
                PAGE_SIZE_USIZE,
            );
        }
    }

    fn assert_syscall1_regs(&self, regs: &Regs, ctx: &str) {
        assert_eq!(regs.rax, self.expected_rax, "{ctx}: rax");
        assert_eq!(regs.orig_rax, self.expected_rax, "{ctx}: orig_rax");
        assert_eq!(regs.rbx, self.init_regs.rbx, "{ctx}: rbx");
        assert_eq!(regs.rcx, self.post_syscall_rip, "{ctx}: rcx");
        assert_eq!(regs.rdx, self.init_regs.rdx, "{ctx}: rdx");
        assert_eq!(regs.rsi, self.init_regs.rsi, "{ctx}: rsi");
        assert_eq!(regs.rdi, self.init_regs.rdi, "{ctx}: rdi");
        assert_eq!(regs.rbp, self.init_regs.rbp, "{ctx}: rbp");
        assert_eq!(regs.rsp, self.init_regs.rsp, "{ctx}: rsp");
        assert_eq!(regs.r8, self.init_regs.r8, "{ctx}: r8");
        assert_eq!(regs.r9, self.init_regs.r9, "{ctx}: r9");
        assert_eq!(regs.r10, self.init_regs.r10, "{ctx}: r10");
        assert_eq!(regs.r11, self.expected_eflags, "{ctx}: r11");
        assert_eq!(regs.r12, self.init_regs.r12, "{ctx}: r12");
        assert_eq!(regs.r13, self.init_regs.r13, "{ctx}: r13");
        assert_eq!(regs.r14, self.init_regs.r14, "{ctx}: r14");
        assert_eq!(regs.r15, self.init_regs.r15, "{ctx}: r15");
        assert_eq!(regs.rip, self.post_syscall_rip, "{ctx}: rip");
        assert_eq!(regs.eflags, self.expected_eflags, "{ctx}: eflags");
        assert_eq!(regs.cs, USER_CS, "{ctx}: cs");
        assert_eq!(regs.ss, USER_DS, "{ctx}: ss");
        assert_eq!(regs.fs_base, self.tls_fs_va, "{ctx}: fs_base");
        assert_eq!(regs.gs_base, self.tls_gs_va, "{ctx}: gs_base");
        assert_eq!(regs.ds, USER_CS, "{ctx}: ds");
        assert_eq!(regs.es, USER32_CS, "{ctx}: es");
        assert_eq!(regs.fs, 0, "{ctx}: fs");
        assert_eq!(regs.gs, 0, "{ctx}: gs");
    }

    fn assert_gs_page_untouched(&self, ctx: &str) {
        // SAFETY: `backing.base` owns 5 pages, so page 3 is valid and no vCPU is running.
        let got = unsafe { read_u64_le(self.backing.base, 3 * PAGE_SIZE_USIZE) };
        assert_eq!(
            got, self.gs_sentinel,
            "{ctx}: guest GS page offset 0 sentinel corrupted"
        );
        // SAFETY: `backing.base` owns 5 pages, so page 3 is valid and no vCPU is running.
        let rest = unsafe {
            core::slice::from_raw_parts(
                (self.backing.base + 3 * PAGE_SIZE_USIZE + 8) as *const u8,
                PAGE_SIZE_USIZE - 8,
            )
        };
        assert!(
            rest.iter().all(|&b| b == 0),
            "{ctx}: guest GS page modified past offset 0"
        );
    }

    fn assert_post_resume(&self, regs: &Regs, ctx: &str) {
        assert_eq!(regs.orig_rax, 60, "{ctx}: syscall #2 nr");
        assert_eq!(regs.rdi, 0x42, "{ctx}: syscall #2 arg");
        assert_eq!(regs.fs_base, self.tls_fs_va, "{ctx}: syscall #2 fs_base");
        assert_eq!(regs.gs_base, self.tls_gs_va, "{ctx}: syscall #2 gs_base");
        assert_eq!(regs.ds, USER_CS, "{ctx}: syscall #2 ds");
        assert_eq!(regs.es, USER32_CS, "{ctx}: syscall #2 es");
        assert_eq!(regs.fs, 0, "{ctx}: syscall #2 fs");
        assert_eq!(regs.gs, 0, "{ctx}: syscall #2 gs");

        // SAFETY: `backing.base` owns 5 pages, `idx < 23`, and no vCPU is running.
        let read_slot =
            |idx: usize| unsafe { read_u64_le(self.backing.base, PAGE_SIZE_USIZE + idx * 8) };
        let expected_slots: [(&str, u64); 23] = [
            ("guest rax", self.syscall_ret_val),
            ("guest rcx", self.post_syscall_rip),
            ("guest rdx", self.init_regs.rdx),
            ("guest rbx", self.init_regs.rbx),
            ("guest rsp", self.init_regs.rsp),
            ("guest rbp", self.init_regs.rbp),
            ("guest rsi", self.init_regs.rsi),
            ("guest rdi", self.init_regs.rdi),
            ("guest r8", self.init_regs.r8),
            ("guest r9", self.init_regs.r9),
            ("guest r10", self.init_regs.r10),
            ("guest r11", self.expected_eflags),
            ("guest r12", self.init_regs.r12),
            ("guest r13", self.init_regs.r13),
            ("guest r14", self.init_regs.r14),
            ("guest r15", self.init_regs.r15),
            ("guest rflags", self.expected_eflags),
            ("guest fs:[0]", self.fs_sentinel),
            ("guest gs:[0]", self.gs_sentinel),
            ("guest ds", USER_CS),
            ("guest es", USER32_CS),
            ("guest fs", 0),
            ("guest gs", 0),
        ];
        for (idx, (name, want)) in expected_slots.into_iter().enumerate() {
            assert_eq!(read_slot(idx), want, "{ctx}: post-resume {name}");
        }
    }

    fn teardown(self, kvm: &KvmPlatform, host: &LinuxHost) {
        kvm.destroy_vcpu(self.vcpu_id).expect("destroy_vcpu");
        kvm.destroy_address_space(self.space)
            .expect("destroy_space");
        host.release_region(self.backing.id)
            .expect("release backing");
    }
}

fn run_lstar_boundary_matrix(kvm: &KvmPlatform, host: &LinuxHost, label: &str) {
    let guest = LstarBoundaryGuest::setup(kvm, host);
    let vcpu = kvm.lookup_vcpu(guest.vcpu_id).expect("lookup_vcpu");
    let space_handle = kvm.lookup_space_handle(guest.space).expect("lookup_space");
    let mut covered = Vec::new();

    for step_idx in 0..=EXPECTED_LSTAR_OFFSETS.len() + 4 {
        guest.clear_result_page();

        let mut regs = guest.init_regs;
        let off = {
            let mut exec = vcpu.exec.lock().unwrap_or_else(|e| e.into_inner());
            let cur_gen = space_handle.tlb_gen.load(Ordering::Acquire);
            let user_rflags = sanitize_user_rflags(regs.eflags);
            let ds_seg = user_data_segment(regs.ds, 0);
            let es_seg = user_data_segment(regs.es, 0);
            let fs_seg = user_data_segment(regs.fs, regs.fs_base);
            let gs_seg = user_data_segment(regs.gs, regs.gs_base);
            exec.base_sregs.cr3 = space_handle.pml4_gpa;
            exec.base_sregs.ds = ds_seg;
            exec.base_sregs.es = es_seg;
            exec.base_sregs.fs = fs_seg;
            exec.base_sregs.gs = gs_seg;
            let entry_sregs = exec.base_sregs;
            let entry_kvm_regs = user_regs_to_kvm_regs(&regs, regs.rip, user_rflags);

            // Break cleanly at LSTAR_VA (offset 0x00) with a HW execution breakpoint so
            // `syscall` runs with TF=0 and saves the exact Ring-3 RFLAGS into R11.
            let mut hw_bp = KvmGuestDebug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
                pad: 0,
                debugreg: [0; 8],
            };
            hw_bp.debugreg[0] = LSTAR_VA;
            hw_bp.debugreg[7] = 0x0000_0403;
            set_guest_debug(&vcpu, &hw_bp);

            if kvm.has_sync_regs {
                // SAFETY: `kvm.has_sync_regs` is verified and we hold `vcpu.exec`.
                unsafe {
                    vcpu.write_sync_regs(&entry_kvm_regs);
                    vcpu.write_sync_sregs(&entry_sregs);
                    vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                    vcpu.set_dirty_regs(KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS);
                }
            } else {
                vcpu.ioctl_set_sregs(&entry_sregs).expect("set_sregs");
                vcpu.ioctl_set_regs(&entry_kvm_regs).expect("set_regs");
            }
            let reason = run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, true);
            assert_eq!(
                reason, KVM_EXIT_DEBUG,
                "{label} step {step_idx}: expected KVM_EXIT_DEBUG at LSTAR_VA"
            );
            exec.loaded_space = Some(guest.space);
            exec.loaded_tlb_gen = cur_gen;
            exec.loaded_fs_base = fs_seg.base;
            exec.loaded_gs_base = gs_seg.base;
            exec.loaded_ds_sel = ds_seg.selector;
            exec.loaded_es_sel = es_seg.selector;
            exec.loaded_fs_sel = fs_seg.selector;
            exec.loaded_gs_sel = gs_seg.selector;
            exec.at_sysret_stub = false;
            exec.at_ring0_exc = false;
            exec.sregs_ring3_synced = false;

            let rip0 = vcpu.ioctl_get_regs().expect("get_regs at LSTAR_VA").rip;
            assert_eq!(
                rip0, LSTAR_VA,
                "{label} step {step_idx}: HW BP missed LSTAR_VA"
            );

            if step_idx > 0 {
                let ss = KvmGuestDebug {
                    control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP,
                    pad: 0,
                    debugreg: [0; 8],
                };
                set_guest_debug(&vcpu, &ss);
                for s in 0..step_idx {
                    let r = run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, false);
                    assert_eq!(
                        r, KVM_EXIT_DEBUG,
                        "{label} step {step_idx} sub-step {s}: expected KVM_EXIT_DEBUG"
                    );
                }
            }

            let cur_rip = vcpu.ioctl_get_regs().expect("get_regs at boundary").rip;
            assert!(
                (LSTAR_VA..=LSTAR_VA + LSTAR_OUT_OFF).contains(&cur_rip),
                "{label} step {step_idx}: rip {cur_rip:#x} outside LSTAR stub"
            );
            let off = cur_rip - LSTAR_VA;

            // Disable guest debug and run the exact async-exit recovery path.
            set_guest_debug(&vcpu, &KvmGuestDebug::default());
            let exit = kvm
                .handle_async_exit(&vcpu, &mut exec, &mut regs)
                .expect("handle_async_exit");
            assert_eq!(
                exit,
                Some(Exit::Syscall),
                "{label} off {off:#x}: expected Exit::Syscall"
            );
            off
        };

        covered.push(off);
        let ctx = format!("{label} off {off:#x}");
        guest.assert_syscall1_regs(&regs, &ctx);

        // Resume via public `Platform::run` as the kernel would after handling the syscall.
        regs.rax = guest.syscall_ret_val;
        assert_eq!(
            kvm.run(guest.vcpu_id, guest.space, &mut regs)
                .expect("resume run"),
            Exit::Syscall,
            "{ctx}: post-resume syscall #2"
        );
        guest.assert_post_resume(&regs, &ctx);

        if off == LSTAR_OUT_OFF {
            break;
        }
    }

    // Verify that one single-step past `LSTAR_OUT_OFF` executes `out 0x80, al` (KVM_EXIT_IO).
    {
        let mut exec = vcpu.exec.lock().unwrap_or_else(|e| e.into_inner());
        let mut hw_bp = KvmGuestDebug {
            control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
            pad: 0,
            debugreg: [0; 8],
        };
        hw_bp.debugreg[0] = LSTAR_VA + LSTAR_OUT_OFF;
        hw_bp.debugreg[7] = 0x0000_0403;
        set_guest_debug(&vcpu, &hw_bp);
        let entry_kvm_regs = user_regs_to_kvm_regs(
            &guest.init_regs,
            guest.init_regs.rip,
            sanitize_user_rflags(guest.init_regs.eflags),
        );
        if kvm.has_sync_regs {
            // SAFETY: `kvm.has_sync_regs` is verified and we hold `vcpu.exec`.
            unsafe {
                vcpu.write_sync_regs(&entry_kvm_regs);
                vcpu.write_sync_sregs(&exec.base_sregs);
                vcpu.set_valid_regs(KVM_SYNC_X86_REGS);
                vcpu.set_dirty_regs(KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS);
            }
        } else {
            vcpu.ioctl_set_sregs(&exec.base_sregs).expect("set_sregs");
            vcpu.ioctl_set_regs(&entry_kvm_regs).expect("set_regs");
        }
        assert_eq!(
            run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, true),
            KVM_EXIT_DEBUG
        );
        assert_eq!(
            vcpu.ioctl_get_regs().expect("get_regs at out").rip,
            LSTAR_VA + LSTAR_OUT_OFF
        );
        set_guest_debug(
            &vcpu,
            &KvmGuestDebug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP,
                pad: 0,
                debugreg: [0; 8],
            },
        );
        assert_eq!(
            run_vcpu_until_exit(&vcpu, kvm.has_sync_regs, false),
            KVM_EXIT_IO
        );
        assert_eq!(vcpu.io_port(), PORT_SYSCALL);
        set_guest_debug(&vcpu, &KvmGuestDebug::default());
        exec.at_sysret_stub = false;
        exec.at_ring0_exc = false;
        exec.sregs_ring3_synced = false;
    }

    assert_eq!(
        covered.as_slice(),
        EXPECTED_LSTAR_OFFSETS,
        "{label}: covered LSTAR offsets did not match all instruction boundaries"
    );

    guest.teardown(kvm, host);
}

fn run_lstar_error_exit_repair(kvm: &KvmPlatform, host: &LinuxHost, label: &str) {
    let guest = LstarBoundaryGuest::setup(kvm, host);
    let vcpu = kvm.lookup_vcpu(guest.vcpu_id).expect("lookup_vcpu");

    for bp_off in [LSTAR_CLOBBER_START, LSTAR_SWAPGS_EXIT_OFF] {
        let ctx = format!("{label} bp {bp_off:#x}");
        guest.clear_result_page();

        let mut hw_bp = KvmGuestDebug {
            control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
            pad: 0,
            debugreg: [0; 8],
        };
        hw_bp.debugreg[0] = LSTAR_VA + bp_off;
        hw_bp.debugreg[7] = 0x0000_0403;
        set_guest_debug(&vcpu, &hw_bp);

        let mut regs = guest.init_regs;
        let err = kvm.run(guest.vcpu_id, guest.space, &mut regs);
        assert!(
            err.is_err(),
            "{ctx}: expected Platform::run error on KVM_EXIT_DEBUG"
        );
        assert_eq!(
            vcpu.ioctl_get_regs().expect("get_regs at bp").rip,
            LSTAR_VA + bp_off,
            "{ctx}: HW BP did not stop at expected LSTAR offset"
        );

        set_guest_debug(&vcpu, &KvmGuestDebug::default());

        let mut regs = guest.init_regs;
        assert_eq!(
            kvm.run(guest.vcpu_id, guest.space, &mut regs)
                .expect("recovery run"),
            Exit::Syscall,
            "{ctx}: recovery run syscall #1"
        );
        guest.assert_syscall1_regs(&regs, &ctx);
        guest.assert_gs_page_untouched(&ctx);

        regs.rax = guest.syscall_ret_val;
        assert_eq!(
            kvm.run(guest.vcpu_id, guest.space, &mut regs)
                .expect("resume run"),
            Exit::Syscall,
            "{ctx}: post-resume syscall #2"
        );
        guest.assert_post_resume(&regs, &ctx);
    }

    guest.teardown(kvm, host);
}

#[test]
fn lstar_stub_every_instruction_boundary_recovers_and_resumes() {
    let host = LinuxHost::new();
    let kvm = match KvmPlatform::with_registry(host.registry()) {
        Ok(p) => p,
        Err(PlatformError::Unsupported) => return,
        Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
    };
    run_lstar_boundary_matrix(&kvm, &host, "sync_regs");

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_lstar_boundary_matrix(&kvm_no_sync, &host, "no_sync_regs");
}

#[test]
fn lstar_stub_error_exit_repairs_kernel_gs_base() {
    let _sigchld = SigchldBlocked::new();
    let host = LinuxHost::new();
    let kvm = match KvmPlatform::with_registry(host.registry()) {
        Ok(p) => p,
        Err(PlatformError::Unsupported) => return,
        Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
    };
    run_lstar_error_exit_repair(&kvm, &host, "sync_regs");

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_lstar_error_exit_repair(&kvm_no_sync, &host, "no_sync_regs");
}

struct JoinGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn lstar_stub_continuous_kick_stress_preserves_regs_and_bases() {
    let host = LinuxHost::new();
    let kvm = match KvmPlatform::with_registry(host.registry()) {
        Ok(p) => Arc::new(p),
        Err(PlatformError::Unsupported) => return,
        Err(e) => panic!("unexpected KvmPlatform error: {e:?}"),
    };

    let backing = host.alloc_backing(4 * PAGE_SIZE_USIZE).expect("alloc");
    let code_va = 0x0000_0001_0040_0000u64;
    let tls_fs_va = 0x0000_0002_0050_0000u64;
    let tls_gs_va = 0x0000_0003_0060_0000u64;
    let stack_va = 0x0000_0004_0070_0000u64;

    let fs_sentinel = 0xdead_beef_cafe_1234u64;
    let gs_sentinel = 0xfeed_face_babe_5678u64;
    // SAFETY: `backing.base` owns 4 writable pages and no vCPU is running yet.
    unsafe {
        write_u64_le(backing.base, PAGE_SIZE_USIZE, fs_sentinel);
        write_u64_le(backing.base, 2 * PAGE_SIZE_USIZE, gs_sentinel);
    }

    // Tight Ring-3 syscall loop that also reads fs:[0] and gs:[0] on every iteration.
    #[rustfmt::skip]
    let code: [u8; 27] = [
        // +0x00: mov r14, fs:[0]
        0x64, 0x4c, 0x8b, 0x34, 0x25, 0x00, 0x00, 0x00, 0x00,
        // +0x09: mov r15, gs:[0]
        0x65, 0x4c, 0x8b, 0x3c, 0x25, 0x00, 0x00, 0x00, 0x00,
        // +0x12: mov eax, 39
        0xb8, 39, 0, 0, 0,
        // +0x17: syscall
        0x0f, 0x05,
        // +0x19: jmp -27 (+0x00)
        0xeb, 0xe5,
    ];
    // SAFETY: `code.len() <= PAGE_SIZE_USIZE` and `backing.base` owns 4 pages.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
    }
    let valid_rips = [
        code_va,
        code_va + 0x09,
        code_va + 0x12,
        code_va + 0x17,
        code_va + 0x19,
    ];
    let post_syscall_rip = code_va + 0x19;

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    for (i, (va, prot)) in [
        (code_va, Prot::READ.union(Prot::EXEC)),
        (tls_fs_va, Prot::READ.union(Prot::WRITE)),
        (tls_gs_va, Prot::READ.union(Prot::WRITE)),
        (stack_va, Prot::READ.union(Prot::WRITE)),
    ]
    .into_iter()
    .enumerate()
    {
        kvm.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: (i as u64) * PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            prot,
        )
        .expect("map");
    }

    let expected_eflags = eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::OF;
    let syscall_ret_val = 0x1357_9bdf_2468_ace0u64;
    let init_regs = Regs {
        rax: syscall_ret_val,
        rbx: 0x1010_2020_3030_4040,
        rcx: post_syscall_rip,
        rdx: 0x2020_3030_4040_5050,
        rsi: 0x3030_4040_5050_6060,
        rdi: 0x4040_5050_6060_7070,
        rbp: 0x5050_6060_7070_8080,
        rsp: stack_va + PAGE_SIZE - 16,
        r8: 0x6060_7070_8080_9090,
        r9: 0x7070_8080_9090_a0a0,
        r10: 0x8080_9090_a0a0_b0b0,
        r11: expected_eflags,
        r12: 0x9090_a0a0_b0b0_c0c0,
        r13: 0xa0a0_b0b0_c0c0_d0d0,
        r14: fs_sentinel,
        r15: gs_sentinel,
        orig_rax: u64::MAX,
        rip: code_va,
        cs: USER_CS,
        eflags: expected_eflags,
        ss: USER_DS,
        fs_base: tls_fs_va,
        gs_base: tls_gs_va,
        ds: USER_CS,
        es: USER32_CS,
        fs: 0,
        gs: 0,
    };
    let mut regs = init_regs;

    let stop = Arc::new(AtomicBool::new(false));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let kicker_stop = Arc::clone(&stop);
    let kicker_kvm = Arc::clone(&kvm);
    let kicker = JoinGuard {
        stop: Arc::clone(&stop),
        handle: Some(std::thread::spawn(move || {
            let mut iter = 0u64;
            while !kicker_stop.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                // Pace kicks across ~20-120 us so the vCPU completes syscalls while kicks
                // continuously arrive across Ring 3 and inside the LSTAR stub.
                let wait_us = 20 + (iter.wrapping_mul(37) % 100);
                let until = std::time::Instant::now() + std::time::Duration::from_micros(wait_us);
                while std::time::Instant::now() < until {
                    if kicker_stop.load(Ordering::Acquire) {
                        return;
                    }
                    core::hint::spin_loop();
                }
                let _ = kicker_kvm.kick(vcpu_id);
                iter = iter.wrapping_add(1);
            }
        })),
    };

    let mut syscalls = 0u64;
    let mut kicks = 0u64;

    while std::time::Instant::now() < deadline {
        let exit = kvm.run(vcpu_id, space, &mut regs).expect("run");
        let async_rip = kvm.last_async_rip.load(Ordering::Relaxed);
        let off_info = if (LSTAR_VA..=LSTAR_VA + LSTAR_OUT_OFF).contains(&async_rip) {
            format!("lstar_off={:#x}", async_rip - LSTAR_VA)
        } else {
            format!("async_rip={async_rip:#x}")
        };

        assert_eq!(regs.rbx, init_regs.rbx, "rbx mismatch ({off_info})");
        assert_eq!(regs.rcx, post_syscall_rip, "rcx mismatch ({off_info})");
        assert_eq!(regs.rdx, init_regs.rdx, "rdx mismatch ({off_info})");
        assert_eq!(regs.rsi, init_regs.rsi, "rsi mismatch ({off_info})");
        assert_eq!(regs.rdi, init_regs.rdi, "rdi mismatch ({off_info})");
        assert_eq!(regs.rbp, init_regs.rbp, "rbp mismatch ({off_info})");
        assert_eq!(regs.rsp, init_regs.rsp, "rsp mismatch ({off_info})");
        assert_eq!(regs.r8, init_regs.r8, "r8 mismatch ({off_info})");
        assert_eq!(regs.r9, init_regs.r9, "r9 mismatch ({off_info})");
        assert_eq!(regs.r10, init_regs.r10, "r10 mismatch ({off_info})");
        assert_eq!(regs.r11, expected_eflags, "r11 mismatch ({off_info})");
        assert_eq!(regs.r12, init_regs.r12, "r12 mismatch ({off_info})");
        assert_eq!(regs.r13, init_regs.r13, "r13 mismatch ({off_info})");
        assert_eq!(regs.r14, fs_sentinel, "r14 (fs:[0]) mismatch ({off_info})");
        assert_eq!(regs.r15, gs_sentinel, "r15 (gs:[0]) mismatch ({off_info})");
        assert_eq!(regs.cs, USER_CS, "cs mismatch ({off_info})");
        assert_eq!(regs.ss, USER_DS, "ss mismatch ({off_info})");
        assert_eq!(regs.fs_base, tls_fs_va, "fs_base mismatch ({off_info})");
        assert_eq!(regs.gs_base, tls_gs_va, "gs_base mismatch ({off_info})");
        assert_eq!(regs.ds, USER_CS, "ds mismatch ({off_info})");
        assert_eq!(regs.es, USER32_CS, "es mismatch ({off_info})");
        assert_eq!(regs.fs, 0, "fs mismatch ({off_info})");
        assert_eq!(regs.gs, 0, "gs mismatch ({off_info})");

        match exit {
            Exit::Syscall => {
                syscalls += 1;
                assert_eq!(regs.eflags, expected_eflags, "eflags mismatch ({off_info})");
                assert_eq!(regs.orig_rax, 39, "orig_rax mismatch ({off_info})");
                assert_eq!(regs.rax, 39, "rax mismatch ({off_info})");
                assert_eq!(regs.rip, post_syscall_rip, "rip mismatch ({off_info})");
                regs.rax = syscall_ret_val;
            }
            Exit::Kicked => {
                kicks += 1;
                assert_eq!(
                    regs.eflags & !eflags::RF,
                    expected_eflags,
                    "kick eflags mismatch ({off_info})"
                );
                assert!(
                    valid_rips.contains(&regs.rip),
                    "unexpected kick rip={:#x} ({off_info})",
                    regs.rip
                );
                let want_rax = if regs.rip == code_va + 0x17 {
                    39
                } else {
                    syscall_ret_val
                };
                assert_eq!(
                    regs.rax, want_rax,
                    "kick rax mismatch at rip={:#x} ({off_info})",
                    regs.rip
                );
            }
            other => panic!("unexpected exit {other:?} ({off_info})"),
        }
    }

    drop(kicker);
    let lstar_async = kvm.lstar_async_exits.load(Ordering::Relaxed);
    println!(
        "lstar_kick_stress: syscalls={syscalls} kicks={kicks} lstar_async_exits={lstar_async}"
    );
    assert!(syscalls > 0, "expected syscalls during 2s kick stress");
    assert!(kicks > 0, "expected Exit::Kicked during 2s kick stress");

    kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy_space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn reset_vcpu_clears_debugregs_events_caches_scratch_and_unsettled_msr() {
    use rvisor_kernel_arch::Arch;

    let _sigchld = SigchldBlocked::new();

    let host = crate::host::LinuxHost::new();
    let kvm = match KvmPlatform::with_registry(host.registry()) {
        Ok(k) => k,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM unit test: /dev/kvm unavailable");
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
    };

    let space_a = kvm.new_address_space().expect("space_a");
    let space_b = kvm.new_address_space().expect("space_b");
    let backing = host.alloc_backing(PAGE_SIZE_USIZE).expect("alloc backing");
    // `nop; mov eax, 39; syscall`
    let code: [u8; 8] = [0x90, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `backing.base` is a fresh writable page of `PAGE_SIZE_USIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), backing.base as *mut u8, code.len());
    }
    let code_va = 0x0000_0000_0040_0000u64;
    for space in [space_a, space_b] {
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    // Run with TF=1 so hardware sets DR6.BS, then run cleanly to syscall (setting at_sysret_stub).
    let mut regs =
        rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
    regs.eflags |= eflags::TF;
    assert_eq!(
        kvm.run(vcpu_id, space_a, &mut regs).expect("single-step"),
        Exit::Signal(SignalInfo {
            signo: SIGTRAP,
            code: TRAP_TRACE,
            addr: code_va + 1,
        })
    );
    regs.eflags &= !eflags::TF;
    regs.ds = USER_CS;
    regs.es = USER32_CS;
    assert_eq!(
        kvm.run(vcpu_id, space_a, &mut regs).expect("syscall"),
        Exit::Syscall
    );

    let vcpu = kvm.lookup_vcpu(vcpu_id).expect("lookup_vcpu");
    let space_a_handle = kvm.lookup_space_handle(space_a).expect("space_a handle");
    let strong_before = Arc::strong_count(&space_a_handle);

    // Also dirty hardware breakpoint DR0/DR7 on `code_va + 1`, set MOV-SS interrupt shadow,
    // and simulate an unsettled `MSR_KERNEL_GS_BASE`.
    {
        let mut exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(exec.at_sysret_stub);
        assert!(exec.cached_space.is_some());
        assert_eq!(exec.loaded_space, Some(space_a));

        let dbg_dirty = KvmDebugregs {
            db: [code_va + 1, 0x1000, 0x2000, 0x3000],
            dr6: DR6_FIXED_1 | (1 << 14) | 1,
            dr7: DR7_FIXED_1 | 1, // L0 enabled on DR0
            flags: 0,
            reserved: [0; 9],
        };
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_DEBUGREGS,
            (&raw const dbg_dirty) as c_long,
        )
        .expect("KVM_SET_DEBUGREGS dirty");

        let mut ev_dirty = KvmVcpuEvents::default();
        // `interrupt.shadow` is byte 11 (`rest[0]` bits 24..32), `flags` is `rest[1]` high 32.
        ev_dirty.rest[0] = 1u64 << 24; // KVM_X86_SHADOW_INT_MOV_SS
        ev_dirty.rest[1] = u64::from(KVM_VCPUEVENT_VALID_SHADOW) << 32;
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_VCPU_EVENTS,
            (&raw const ev_dirty) as c_long,
        )
        .expect("KVM_SET_VCPU_EVENTS dirty");

        vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, 0x0000_0000_1234_0000)
            .expect("dirty MSR_KERNEL_GS_BASE");
        exec.kernel_gs_base_unsettled = true;
    }
    kvm.kick(vcpu_id).expect("pre-kick");

    kvm.reset_vcpu(vcpu_id).expect("reset_vcpu");

    assert!(
        Arc::strong_count(&space_a_handle) < strong_before,
        "reset_vcpu must drop cached SpaceHandle Arc"
    );
    {
        let exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!exec.at_sysret_stub);
        assert!(!exec.at_ring0_exc);
        assert!(!exec.sregs_ring3_synced);
        assert!(!exec.kernel_gs_base_unsettled);
        assert!(exec.cached_space.is_none());
        assert!(exec.loaded_space.is_none());
        assert_eq!(exec.loaded_tlb_gen, 0);
        assert_eq!(exec.loaded_fs_base, 0);
        assert_eq!(exec.loaded_gs_base, 0);
        assert_eq!(exec.loaded_ds_sel, 0);
        assert_eq!(exec.loaded_es_sel, 0);
        assert_eq!(exec.loaded_fs_sel, 0);
        assert_eq!(exec.loaded_gs_sel, 0);
        assert_eq!(exec.base_sregs.cr3, 0);
        assert_eq!(exec.base_sregs.ds.selector, 0);
        assert_eq!(exec.base_sregs.es.selector, 0);
        assert_eq!(exec.base_sregs.fs.selector, 0);
        assert_eq!(exec.base_sregs.gs.selector, 0);

        let mut dbg_after = KvmDebugregs::default();
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_GET_DEBUGREGS,
            (&raw mut dbg_after) as c_long,
        )
        .expect("KVM_GET_DEBUGREGS after reset");
        assert_eq!(dbg_after.db, [0; 4], "DR0..3 must be cleared");
        assert_eq!(
            dbg_after.dr6 & 0x400f,
            0,
            "DR6.BS and DR6.B0..B3 must be clear"
        );
        assert_eq!(dbg_after.dr7, DR7_FIXED_1, "DR7 must be reset default");

        let mut ev_after = KvmVcpuEvents::default();
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_GET_VCPU_EVENTS,
            (&raw mut ev_after) as c_long,
        )
        .expect("KVM_GET_VCPU_EVENTS after reset");
        assert_eq!(ev_after.exception_injected, 0);
        assert_eq!(ev_after.exception_pending, 0);
        assert_eq!(
            (ev_after.rest[0] >> 24) & 0xff,
            0,
            "interrupt.shadow must be 0"
        );

        let msr_after = vcpu
            .ioctl_get_msr(MSR_KERNEL_GS_BASE)
            .expect("get MSR_KERNEL_GS_BASE");
        assert_eq!(msr_after, vcpu_scratch_va(vcpu.sys_page_idx));

        let page_host = kvm.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
        for off in (VCPU_SCRATCH_OFFSET..PAGE_SIZE_USIZE).step_by(8) {
            // SAFETY: `page_host` is this vCPU's dedicated 4 KiB Slot-0 page and we hold `vcpu.exec`.
            let word = unsafe { read_u64_le(page_host, off) };
            assert_eq!(
                word, 0,
                "per-vCPU Slot-0 scratch/stack offset {off:#x} must be zeroed"
            );
        }
    }
    assert!(!vcpu.notify.kick_pending.load(Ordering::Acquire));

    // Running in space_b must NOT hit DR0 breakpoint at `code_va + 1` or Exit::Kicked.
    let mut regs_b =
        rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
    assert_eq!(
        kvm.run(vcpu_id, space_b, &mut regs_b)
            .expect("run in space_b after reset"),
        Exit::Syscall
    );
    assert_eq!(regs_b.orig_rax, 39);

    drop(space_a_handle);
    drop(vcpu);
    kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
    kvm.destroy_address_space(space_b).expect("destroy_space_b");
    kvm.destroy_address_space(space_a).expect("destroy_space_a");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn pf_exit_uses_ring0_iret_fast_path_for_demand_and_cow_faults() {
    use rvisor_kernel_arch::Arch;

    let _sigchld = SigchldBlocked::new();

    let host = crate::host::LinuxHost::new();
    let kvm = match KvmPlatform::with_registry(host.registry()) {
        Ok(k) => k,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM unit test: /dev/kvm unavailable");
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
    };
    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu_id = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_backing = host
        .alloc_backing(PAGE_SIZE_USIZE)
        .expect("alloc code backing");
    let data_backing = host
        .alloc_backing(PAGE_SIZE_USIZE)
        .expect("alloc data backing");
    let code_va = 0x0000_0000_0040_0000u64;
    let data_va = 0x0000_0000_0060_0000u64;
    let sentinel = 0x1122_3344_5566_7788u64;

    // mov [rdi], rbx; mov eax, 60; syscall
    let code: [u8; 10] = [0x48, 0x89, 0x1f, 0xb8, 60, 0, 0, 0, 0x0f, 0x05];
    // SAFETY: `code_backing.base` is a fresh writable page of `PAGE_SIZE_USIZE` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), code_backing.base as *mut u8, code.len());
    }
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut regs =
        rvisor_kernel_arch::x86_64::X86_64::init_user_regs(code_va, 0x0000_0000_0050_0000);
    regs.rdi = data_va;
    regs.rbx = sentinel;

    // 1. Unmapped write faults -> sets `at_ring0_exc` when `has_sync_regs` is active.
    assert_eq!(
        kvm.run(vcpu_id, space, &mut regs)
            .expect("first demand fault"),
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    let vcpu = kvm.lookup_vcpu(vcpu_id).expect("lookup vcpu");
    {
        let exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(exec.at_ring0_exc, kvm.has_sync_regs);
        assert!(!exec.at_sysret_stub);
    }

    // 2. Map data_va READ-only (does not bump tlb_gen) -> resumes via `pop rax; iretq`
    //    without `KVM_SYNC_X86_SREGS`, then faults again with WRITE.
    kvm.map(
        space,
        GuestRange::new(data_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("map data RO");
    assert_eq!(
        kvm.run(vcpu_id, space, &mut regs)
            .expect("second RO write fault"),
        Exit::Fault {
            addr: data_va,
            access: Access::WRITE,
        }
    );
    let gen_before_protect = {
        let exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(exec.at_ring0_exc, kvm.has_sync_regs);
        exec.loaded_tlb_gen
    };

    // 3. Upgrade data_va to READ|WRITE (bumps tlb_gen) -> resumes via `TLB_FLUSH_STUB_VA`
    //    without `KVM_SYNC_X86_SREGS`, stores `sentinel`, and reaches `syscall`.
    kvm.protect(
        space,
        GuestRange::new(data_va, PAGE_SIZE),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("protect data RW");
    assert_eq!(
        kvm.run(vcpu_id, space, &mut regs)
            .expect("post-COW syscall"),
        Exit::Syscall
    );
    assert_eq!(regs.orig_rax, 60);
    {
        let exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(exec.at_sysret_stub);
        assert!(!exec.at_ring0_exc);
        assert!(exec.loaded_tlb_gen > gen_before_protect);
    }

    // SAFETY: `data_backing.base` is a valid readable page of `PAGE_SIZE_USIZE` bytes.
    let got = unsafe { core::ptr::read_unaligned(data_backing.base as *const u64) };
    assert_eq!(got, sentinel);

    drop(vcpu);
    kvm.destroy_vcpu(vcpu_id).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy_space");
    host.release_region(data_backing.id)
        .expect("release data backing");
    host.release_region(code_backing.id)
        .expect("release code backing");
}
