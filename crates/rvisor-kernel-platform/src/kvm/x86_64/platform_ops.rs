//! [`Platform`] trait implementation for [`KvmPlatform`].

use core::ffi::c_long;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};

use rvisor_kernel_arch::x86_64::{PAGE_SIZE, USER_DS, X86_64_LAYOUT};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};

use super::super::dirty_ring::VcpuDirtyRing;
use super::super::sys::{
    EIO, KVM_SET_DEVICE_ATTR, KvmDeviceAttr, errno_to_platform_error, kvm_ioctl,
};
use super::super::vm::RunPage;
use super::cpuid::{build_vcpu_cpuid, set_vcpu_cpuid};
use super::memslots::SlotCountAcc;
use super::page_table::{PTE_ACCESSED, PTE_PRESENT, PTE_WRITABLE, free_user_page_tables};
use super::sys_ram::{
    CR4_OSXSAVE, DR6_FIXED_1, DR7_FIXED_1, GUEST_CR0, GUEST_CR4_BASE, GUEST_EFER, GUEST_MSR_SFMASK,
    GUEST_MSR_STAR, IDT_VA, KERNEL_PML4_INDEX, KERNEL_VA_BASE, KVM_VCPUEVENT_VALID_NMI_PENDING,
    KVM_VCPUEVENT_VALID_SHADOW, LSTAR_VA, MSR_CSTAR, MSR_KERNEL_GS_BASE, MSR_LSTAR, MSR_SFMASK,
    MSR_STAR, PAGE_SIZE_USIZE, SYS_RAM_PAGES, VCPU_GDT_LIMIT, VCPU_GDT_OFFSET, VCPU_SCRATCH_OFFSET,
    VCPU_TSS_OFFSET, init_vcpu_sys_page, send_kick_signal, tss_segment, unusable_ldt_segment,
    user_cs_segment, user_ds_segment, vcpu_scratch_va,
};
use super::uapi::{
    KVM_GET_SREGS, KVM_SET_DEBUGREGS, KVM_SET_MSRS, KVM_SET_VCPU_EVENTS, KVM_SET_XCRS,
    KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, KvmDebugregs, KvmDtable, KvmMsrEntry, KvmMsrs,
    KvmSregs, KvmVcpuEvents, KvmXcr, KvmXcrs,
};
use super::vcpu::{
    AddressSpace, SpaceHandle, Vcpu, VcpuExecState, VcpuNotify, read_fp_bytes_from_vcpu,
    write_fp_bytes_to_vcpu,
};
use super::{KvmDirtyMode, KvmPlatform};

impl Platform for KvmPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: true,
            native_dirty_tracking: true,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: self.xsave.layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let mut st = self
            .space_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let vm_raw = self.vm.as_raw_fd();
        let pml4 = st.arena.alloc_page(
            vm_raw,
            || {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_slot_id()
            },
            |slot_id| {
                self.memslots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .free_slot_id(slot_id);
            },
        )?;

        // Install the shared supervisor-only kernel subtree at `PML4[256]` (`U/S = 0`).
        st.arena.pte_store(
            pml4.host_base,
            KERNEL_PML4_INDEX,
            self.kernel_pdpt_gpa | PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED,
            Ordering::Release,
        );

        let id = SpaceId(st.next_space_id);
        st.next_space_id = st
            .next_space_id
            .checked_add(1)
            .ok_or(PlatformError::OutOfMemory)?;
        let handle = Arc::new(SpaceHandle {
            id,
            pml4_gpa: pml4.gpa,
            tlb_gen: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            quiescing: AtomicU32::new(0),
        });
        st.spaces.insert(id, AddressSpace { handle, pml4 });
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = st
                .spaces
                .remove(&space)
                .ok_or(PlatformError::InvalidArgument)?;
            removed.handle.alive.store(false, Ordering::SeqCst);
            removed.handle.tlb_gen.fetch_add(1, Ordering::SeqCst);
            removed
        };

        // Drain every vCPU currently running in `space` before recycling any
        // page-table page back into the arena free list.
        self.shootdown_space(space, u64::MAX);

        let counts = {
            let mut st = self
                .space_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut slot_acc = SlotCountAcc::new(&self.memslots);
            free_user_page_tables(&mut st.arena, removed.pml4, &mut slot_acc);
            slot_acc.counts
        };

        if !counts.is_empty() {
            let mut ms = self
                .memslots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ms.release_page_counts(self.vm.as_raw_fd(), &self.registry, &counts);
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        // Reserve a per-vCPU Slot-0 page and KVM vCPU index up front.
        let (sys_page_idx, kvm_vcpu_idx) = {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let page_idx = if let Some(recycled) = vt.free_sys_pages.pop() {
                recycled
            } else if vt.next_sys_page < SYS_RAM_PAGES {
                let idx = vt.next_sys_page;
                vt.next_sys_page += 1;
                idx
            } else {
                return Err(PlatformError::OutOfMemory);
            };
            let idx = vt.next_kvm_vcpu_idx;
            vt.next_kvm_vcpu_idx = vt
                .next_kvm_vcpu_idx
                .checked_add(1)
                .ok_or(PlatformError::OutOfMemory)?;
            (page_idx, idx)
        };

        let release_page = || {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.free_sys_pages.push(sys_page_idx);
        };

        let vcpu_fd = match self.vm.create_vcpu(kvm_vcpu_idx) {
            Ok(fd) => fd,
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        };

        // Map `struct kvm_run` shared page(s) and immediately hand ownership to
        // `VcpuNotify` so every error path and concurrent `kick`/`shootdown`
        // keeps the mapping live and unmaps it deterministically on `Drop`.
        let run = match RunPage::map(vcpu_fd.as_raw_fd(), self.vcpu_mmap_size) {
            Ok(run) => run,
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        };
        let notify = Arc::new(VcpuNotify {
            active_space: AtomicU64::new(0),
            running_tlb_gen: AtomicU64::new(0),
            run_tid: AtomicI32::new(0),
            kick_pending: AtomicBool::new(false),
            shootdown_pending: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            run,
        });

        let dirty_ring = if self.dirty_mode == KvmDirtyMode::DirtyRing {
            match VcpuDirtyRing::map(vcpu_fd.as_raw_fd(), self.dirty_ring_size) {
                Ok(ring) => Some(ring),
                Err(err) => {
                    release_page();
                    return Err(errno_to_platform_error(err));
                }
            }
        } else {
            None
        };

        // Populate this vCPU's dedicated GDT + 64-bit TSS page in Slot 0.
        init_vcpu_sys_page(self.sys_ram_base, sys_page_idx);
        let page_va = KERNEL_VA_BASE + (sys_page_idx as u64) * PAGE_SIZE;

        // Configure CPUID first (KVM validates CR4 / XCR0 / MSRs against CPUID).
        let (cpuid_entries, enable_osxsave, guest_xcr0) = build_vcpu_cpuid(
            &self.supported_cpuid,
            &self.xsave,
            &cfg.cpu_features,
            kvm_vcpu_idx,
        );
        if let Err(e) = set_vcpu_cpuid(vcpu_fd.as_raw_fd(), &cpuid_entries) {
            release_page();
            return Err(e);
        }

        // Configure SYSCALL/SYSRET MSRs (`STAR`, `LSTAR`, `CSTAR`, `SFMASK`, `KERNEL_GS_BASE`).
        let msrs = KvmMsrs {
            nmsrs: 5,
            pad: 0,
            entries: [
                KvmMsrEntry {
                    index: MSR_STAR,
                    reserved: 0,
                    data: GUEST_MSR_STAR,
                },
                KvmMsrEntry {
                    index: MSR_LSTAR,
                    reserved: 0,
                    data: LSTAR_VA,
                },
                KvmMsrEntry {
                    index: MSR_CSTAR,
                    reserved: 0,
                    data: 0,
                },
                KvmMsrEntry {
                    index: MSR_SFMASK,
                    reserved: 0,
                    data: GUEST_MSR_SFMASK,
                },
                KvmMsrEntry {
                    index: MSR_KERNEL_GS_BASE,
                    reserved: 0,
                    data: vcpu_scratch_va(sys_page_idx),
                },
            ],
        };
        match kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_SET_MSRS,
            (&raw const msrs) as c_long,
        ) {
            Ok(5) => {}
            Ok(_) => {
                release_page();
                return Err(PlatformError::Backend(EIO));
            }
            Err(err) => {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        if self.has_tsc_offset_ctrl {
            let offset = 0u64;
            let attr = KvmDeviceAttr {
                flags: 0,
                group: KVM_VCPU_TSC_CTRL,
                attr: KVM_VCPU_TSC_OFFSET,
                addr: (&raw const offset) as u64,
            };
            if let Err(err) = kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_DEVICE_ATTR,
                (&raw const attr) as c_long,
            ) {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        // Read initial `sregs` to preserve KVM's default `apic_base`.
        let mut base_sregs = KvmSregs::default();
        if let Err(err) = kvm_ioctl(
            vcpu_fd.as_raw_fd(),
            KVM_GET_SREGS,
            (&raw mut base_sregs) as c_long,
        ) {
            release_page();
            return Err(errno_to_platform_error(err));
        }

        let mut cr4 = GUEST_CR4_BASE;
        if enable_osxsave && self.has_xsave && self.has_xcrs {
            cr4 |= CR4_OSXSAVE;
        }

        base_sregs.cr0 = GUEST_CR0;
        base_sregs.cr2 = 0;
        base_sregs.cr3 = 0;
        base_sregs.cr4 = cr4;
        base_sregs.cr8 = 0;
        base_sregs.efer = GUEST_EFER;
        base_sregs.interrupt_bitmap = [0; 4];
        base_sregs.gdt = KvmDtable {
            base: page_va + VCPU_GDT_OFFSET as u64,
            limit: VCPU_GDT_LIMIT,
            padding: [0; 3],
        };
        base_sregs.idt = KvmDtable {
            base: IDT_VA,
            limit: (PAGE_SIZE - 1) as u16,
            padding: [0; 3],
        };
        base_sregs.cs = user_cs_segment();
        base_sregs.ss = user_ds_segment(USER_DS as u16, 0);
        base_sregs.ds = user_ds_segment(0, 0);
        base_sregs.es = user_ds_segment(0, 0);
        base_sregs.fs = user_ds_segment(0, 0);
        base_sregs.gs = user_ds_segment(0, 0);
        base_sregs.tr = tss_segment(page_va + VCPU_TSS_OFFSET as u64);
        base_sregs.ldt = unusable_ldt_segment();

        // Program XCR0 (`guest_xcr0`) if OSXSAVE is active; propagate errors.
        if enable_osxsave && self.has_xsave && self.has_xcrs {
            let mut xcrs = KvmXcrs {
                nr_xcrs: 1,
                flags: 0,
                ..KvmXcrs::default()
            };
            xcrs.xcrs[0] = KvmXcr {
                xcr: 0,
                reserved: 0,
                value: guest_xcr0,
            };
            if let Err(err) = kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_XCRS,
                (&raw const xcrs) as c_long,
            ) {
                release_page();
                return Err(errno_to_platform_error(err));
            }
        }

        // Initialize clean Linux x86-64 user FPU/SSE/XSAVE state (`fcw = 0x037f, mxcsr = 0x1f80`).
        let init_fp = self.xsave.init_image();
        if let Err(e) = write_fp_bytes_to_vcpu(
            vcpu_fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            guest_xcr0,
            &init_fp,
        ) {
            release_page();
            return Err(e);
        }

        let vcpu = Arc::new(Vcpu {
            fd: vcpu_fd,
            sys_page_idx,
            xcr0: guest_xcr0,
            notify,
            dirty_ring,
            exec: Mutex::new(VcpuExecState {
                at_sysret_stub: false,
                at_ring0_exc: false,
                sregs_ring3_synced: false,
                kernel_gs_base_unsettled: false,
                cached_space: None,
                loaded_space: None,
                loaded_tlb_gen: 0,
                loaded_fs_base: 0,
                loaded_gs_base: 0,
                loaded_ds_sel: 0,
                loaded_es_sel: 0,
                loaded_fs_sel: 0,
                loaded_gs_sel: 0,
                base_sregs,
            }),
        });

        let mut vt = self
            .vcpu_table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = if !vt.vcpus.contains_key(&cfg.id) {
            cfg.id
        } else {
            loop {
                let candidate = VcpuId(vt.next_vcpu_id);
                vt.next_vcpu_id = vt.next_vcpu_id.wrapping_add(1);
                if !vt.vcpus.contains_key(&candidate) {
                    break candidate;
                }
            }
        };
        vt.vcpus.insert(id, vcpu);
        Ok(id)
    }

    fn destroy_vcpu(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        // Keep the vCPU visible in `vcpu_table` while draining any active `run()`
        // so concurrent `shootdown_space()` calls never miss it and `sys_page_idx`
        // is never recycled while its live GDT/TSS/stack page is in use.
        let vcpu = {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus
                .get(&vcpu_id)
                .cloned()
                .ok_or(PlatformError::InvalidArgument)?
        };
        if vcpu.notify.destroyed.swap(true, Ordering::SeqCst) {
            return Err(PlatformError::InvalidArgument);
        }

        let mut spins = 0u32;
        let exec_guard = loop {
            vcpu.notify.kick_pending.store(true, Ordering::SeqCst);
            vcpu.notify
                .immediate_exit_atomic()
                .store(1, Ordering::SeqCst);
            let tid = vcpu.notify.run_tid.load(Ordering::SeqCst);
            if tid > 0 {
                send_kick_signal(self.pid, tid);
            }
            match vcpu.exec.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    spins = spins.saturating_add(1);
                    if spins < 16 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(50));
                    }
                }
            }
        };
        // Drain this vCPU's dirty ring into the VM-wide pending buffer BEFORE
        // closing `vcpu_fd` so dirty pages from an exited thread are never lost.
        if self.dirty_mode == KvmDirtyMode::DirtyRing {
            let _ = self.drain_vcpu_dirty_ring(&vcpu, false);
        }

        // Release `exec` before acquiring `vcpu_table.write()` (zero lock nesting).
        // Any late caller that already cloned `Arc<Vcpu>` observes `destroyed == true`
        // immediately after locking `exec` without touching `sys_page_idx` or `KVM_RUN`.
        drop(exec_guard);

        let removed = {
            let mut vt = self
                .vcpu_table
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = vt.vcpus.remove(&vcpu_id);
            vt.free_sys_pages.push(vcpu.sys_page_idx);
            removed
        };
        drop(removed);
        drop(vcpu);
        Ok(())
    }

    fn reset_vcpu(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let mut exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }

        // `rest[1]` high 32 bits are `struct kvm_vcpu_events::flags`.
        let mut ev = KvmVcpuEvents::default();
        ev.rest[1] = u64::from(KVM_VCPUEVENT_VALID_SHADOW | KVM_VCPUEVENT_VALID_NMI_PENDING) << 32;
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_VCPU_EVENTS,
            (&raw const ev) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        let dbg = KvmDebugregs {
            db: [0; 4],
            dr6: DR6_FIXED_1,
            dr7: DR7_FIXED_1,
            flags: 0,
            reserved: [0; 9],
        };
        kvm_ioctl(
            vcpu.fd.as_raw_fd(),
            KVM_SET_DEBUGREGS,
            (&raw const dbg) as c_long,
        )
        .map_err(errno_to_platform_error)?;

        if exec.kernel_gs_base_unsettled {
            vcpu.ioctl_set_msr(MSR_KERNEL_GS_BASE, vcpu_scratch_va(vcpu.sys_page_idx))?;
            exec.kernel_gs_base_unsettled = false;
        }

        // Zero the scratch area and Ring-0 exception stack; GDT (0x000) and TSS (0x100) are invariant.
        let page_host = self.sys_ram_base + vcpu.sys_page_idx * PAGE_SIZE_USIZE;
        // SAFETY: `vcpu.sys_page_idx < SYS_RAM_PAGES` and `VCPU_SCRATCH_OFFSET < PAGE_SIZE_USIZE`,
        // and holding `vcpu.exec` guarantees no guest execution accesses this Slot-0 page.
        unsafe {
            core::ptr::write_bytes(
                (page_host + VCPU_SCRATCH_OFFSET) as *mut u8,
                0,
                PAGE_SIZE_USIZE - VCPU_SCRATCH_OFFSET,
            );
        }

        exec.at_sysret_stub = false;
        exec.at_ring0_exc = false;
        exec.sregs_ring3_synced = false;
        exec.cached_space = None;
        exec.loaded_space = None;
        exec.loaded_tlb_gen = 0;
        exec.loaded_fs_base = 0;
        exec.loaded_gs_base = 0;
        exec.loaded_ds_sel = 0;
        exec.loaded_es_sel = 0;
        exec.loaded_fs_sel = 0;
        exec.loaded_gs_sel = 0;
        exec.base_sregs.cr3 = 0;
        exec.base_sregs.ds = user_ds_segment(0, 0);
        exec.base_sregs.es = user_ds_segment(0, 0);
        exec.base_sregs.fs = user_ds_segment(0, 0);
        exec.base_sregs.gs = user_ds_segment(0, 0);

        vcpu.notify.kick_pending.store(false, Ordering::SeqCst);
        vcpu.notify.shootdown_pending.store(false, Ordering::SeqCst);
        vcpu.notify.running_tlb_gen.store(0, Ordering::Release);
        vcpu.notify
            .immediate_exit_atomic()
            .store(0, Ordering::SeqCst);
        if self.has_sync_regs {
            // SAFETY: `self.has_sync_regs` is verified and we hold `vcpu.exec`.
            unsafe {
                vcpu.set_dirty_regs(0);
            }
        }

        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.map_impl(space, at, src, prot)
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        self.protect_impl(space, at, prot)
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.unmap_impl(space, at)
    }

    fn run(&self, vcpu_id: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        self.run_impl(vcpu_id, space, regs)
    }

    fn get_fp_state(&self, vcpu_id: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < self.xsave.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let _exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        read_fp_bytes_from_vcpu(
            vcpu.fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            vcpu.xcr0,
            out,
        )
    }

    fn set_fp_state(&self, vcpu_id: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < self.xsave.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu = self.lookup_vcpu(vcpu_id)?;
        let _exec = vcpu
            .exec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if vcpu.notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        write_fp_bytes_to_vcpu(
            vcpu.fd.as_raw_fd(),
            self.has_xsave,
            &self.xsave,
            vcpu.xcr0,
            data,
        )
    }

    fn kick(&self, vcpu_id: VcpuId) -> Result<(), PlatformError> {
        let notify = {
            let vt = self
                .vcpu_table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vt.vcpus
                .get(&vcpu_id)
                .map(|v| Arc::clone(&v.notify))
                .ok_or(PlatformError::InvalidArgument)?
        };
        if notify.destroyed.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }

        notify.kick_pending.store(true, Ordering::SeqCst);
        notify.immediate_exit_atomic().store(1, Ordering::SeqCst);
        let tid = notify.run_tid.load(Ordering::SeqCst);
        if tid > 0 {
            send_kick_signal(self.pid, tid);
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError> {
        self.set_dirty_tracking_impl(enabled)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        self.take_dirty_impl()
    }
}
