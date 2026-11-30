//! Benchmark comparing Linux x86-64 KVM dirty-page tracking mechanisms:
//!
//! - **(A) Legacy `KVM_GET_DIRTY_LOG`**: unconditionally re-write-protects the
//!   entire memslot and flushes TLBs on every `KVM_GET_DIRTY_LOG`.
//! - **(B) `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` + `KVM_CLEAR_DIRTY_LOG`**:
//!   `KVM_GET_DIRTY_LOG` reads the bitmap without re-protecting; `KVM_CLEAR_DIRTY_LOG`
//!   is invoked only on dirty 64-page-aligned chunks (0 clear ioctls on a clean pass).
//! - **(C) `KVM_CAP_DIRTY_LOG_RING` + `KVM_RESET_DIRTY_RINGS`**: per-vCPU 64 KiB
//!   ring buffer (4096 `kvm_dirty_gfn` entries) harvested in O(dirty) time, handling
//!   `KVM_EXIT_DIRTY_RING_FULL` transparently.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-kernel-platform --bench kvm_dirty_log
//! ```

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_bench {
    use core::ffi::{c_char, c_int, c_long, c_void};
    use core::sync::atomic::{AtomicU32, Ordering};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::time::Instant;

    const SYS_IOCTL: c_long = 16;
    const O_RDWR: c_int = 2;
    const O_CLOEXEC: c_int = 0x80000;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const MAP_SHARED: c_int = 0x01;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
    const MADV_NOHUGEPAGE: c_int = 15;
    const EINTR: i32 = 4;

    const PAGE_SIZE: usize = 4096;
    const PAGE_SIZE_U64: u64 = 4096;
    const HUGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;

    // KVM ioctls
    const KVM_GET_API_VERSION: c_long = 0xae00;
    const KVM_CREATE_VM: c_long = 0xae01;
    const KVM_CHECK_EXTENSION: c_long = 0xae03;
    const KVM_GET_VCPU_MMAP_SIZE: c_long = 0xae04;
    const KVM_GET_SUPPORTED_CPUID: c_long = 0xc008_ae05;
    const KVM_CREATE_VCPU: c_long = 0xae41;
    const KVM_GET_DIRTY_LOG: c_long = 0x4010_ae42;
    const KVM_SET_USER_MEMORY_REGION: c_long = 0x4020_ae46;
    const KVM_SET_TSS_ADDR: c_long = 0xae47;
    const KVM_SET_IDENTITY_MAP_ADDR: c_long = 0x4008_ae48;
    const KVM_RUN: c_long = 0xae80;
    const KVM_SET_REGS: c_long = 0x4090_ae82;
    const KVM_GET_SREGS: c_long = 0x8138_ae83;
    const KVM_SET_SREGS: c_long = 0x4138_ae84;
    const KVM_SET_CPUID2: c_long = 0x4008_ae90;
    const KVM_ENABLE_CAP: c_long = 0x4068_aea3;
    const KVM_CLEAR_DIRTY_LOG: c_long = 0xc018_aec0;
    const KVM_RESET_DIRTY_RINGS: c_long = 0xaec7;

    // KVM capabilities & flags
    const KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2: c_long = 168;
    const KVM_CAP_DIRTY_LOG_RING: c_long = 192;
    const KVM_CAP_DIRTY_LOG_RING_ACQ_REL: c_long = 223;
    const KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE: u64 = 1 << 0;
    const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;

    const KVM_EXIT_IO: u32 = 2;
    const KVM_EXIT_DIRTY_RING_FULL: u32 = 31;

    const KVM_DIRTY_LOG_PAGE_OFFSET: usize = 64;
    const KVM_DIRTY_GFN_F_DIRTY: u32 = 1 << 0;
    const KVM_DIRTY_GFN_F_RESET: u32 = 1 << 1;
    const KVM_DIRTY_GFN_F_MASK: u32 = 0x3;

    const DIRTY_RING_SIZE_BYTES: usize = 64 * 1024; // 64 KiB = 4096 entries
    const DIRTY_RING_ENTRIES: usize = DIRTY_RING_SIZE_BYTES / core::mem::size_of::<KvmDirtyGfn>();

    const KVM_RUN_OFF_EXIT_REASON: usize = 8;

    const SYS_RAM_SIZE: usize = 2 * 1024 * 1024;
    const CODE_GPA: u64 = 0x1_0000;
    const DATA_SLOT_ID: u32 = 1;
    const DATA_GPA: u64 = 0x1_0000_0000; // 4 GiB

    const CR0_PE: u64 = 1 << 0;
    const CR0_MP: u64 = 1 << 1;
    const CR0_ET: u64 = 1 << 4;
    const CR0_NE: u64 = 1 << 5;
    const CR0_WP: u64 = 1 << 16;
    const CR0_PG: u64 = 1 << 31;
    const CR4_PAE: u64 = 1 << 5;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;

    const PTE_PRESENT: u64 = 1 << 0;
    const PTE_WRITABLE: u64 = 1 << 1;
    const PDE_PS: u64 = 1 << 7;

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmUserspaceMemoryRegion {
        slot: u32,
        flags: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        userspace_addr: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct KvmDirtyLog {
        slot: u32,
        padding1: u32,
        dirty_bitmap: *mut u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct KvmClearDirtyLog {
        slot: u32,
        num_pages: u32,
        first_page: u64,
        dirty_bitmap: *mut u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct KvmEnableCap {
        cap: u32,
        flags: u32,
        args: [u64; 4],
        pad: [u8; 64],
    }

    #[repr(C)]
    struct KvmDirtyGfn {
        flags: u32,
        slot: u32,
        offset: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmRegs {
        rax: u64,
        rbx: u64,
        rcx: u64,
        rdx: u64,
        rsi: u64,
        rdi: u64,
        rsp: u64,
        rbp: u64,
        r8: u64,
        r9: u64,
        r10: u64,
        r11: u64,
        r12: u64,
        r13: u64,
        r14: u64,
        r15: u64,
        rip: u64,
        rflags: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmSegment {
        base: u64,
        limit: u32,
        selector: u16,
        typ: u8,
        present: u8,
        dpl: u8,
        db: u8,
        s: u8,
        l: u8,
        g: u8,
        avl: u8,
        unusable: u8,
        padding: u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmDtable {
        base: u64,
        limit: u16,
        padding: [u16; 3],
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmSregs {
        cs: KvmSegment,
        ds: KvmSegment,
        es: KvmSegment,
        fs: KvmSegment,
        gs: KvmSegment,
        ss: KvmSegment,
        tr: KvmSegment,
        ldt: KvmSegment,
        gdt: KvmDtable,
        idt: KvmDtable,
        cr0: u64,
        cr2: u64,
        cr3: u64,
        cr4: u64,
        cr8: u64,
        efer: u64,
        apic_base: u64,
        interrupt_bitmap: [u64; 4],
    }

    const _: () = {
        assert!(core::mem::size_of::<KvmEnableCap>() == 104);
        assert!(core::mem::size_of::<KvmClearDirtyLog>() == 24);
        assert!(core::mem::size_of::<KvmDirtyGfn>() == 16);
    };

    unsafe extern "C" {
        fn syscall(num: c_long, ...) -> c_long;
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn madvise(addr: *mut c_void, length: usize, advice: c_int) -> c_int;
    }

    fn last_errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn kvm_ioctl(fd: RawFd, req: c_long, arg: c_long) -> Result<c_long, i32> {
        loop {
            let rc = unsafe { syscall(SYS_IOCTL, fd as c_long, req, arg) };
            if rc >= 0 {
                return Ok(rc);
            }
            let err = last_errno();
            if err == EINTR {
                continue;
            }
            return Err(err);
        }
    }

    fn alloc_anon(len: usize, nohuge: bool) -> *mut u8 {
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(
            ptr,
            MAP_FAILED,
            "mmap({len}) failed: errno={}",
            last_errno()
        );
        if nohuge {
            let _ = unsafe { madvise(ptr, len, MADV_NOHUGEPAGE) };
        }
        ptr.cast::<u8>()
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum Mechanism {
        LegacyBitmap,
        ManualClear,
        DirtyRing,
    }

    impl Mechanism {
        fn name(self) -> &'static str {
            match self {
                Self::LegacyBitmap => "legacy_get_dirty_log",
                Self::ManualClear => "manual_clear_dirty_log",
                Self::DirtyRing => "dirty_ring_64k",
            }
        }
    }

    struct RawVm {
        _kvm_fd: OwnedFd,
        vm_fd: OwnedFd,
        vcpu_fd: OwnedFd,
        kvm_run: *mut u8,
        kvm_run_size: usize,
        dirty_ring: *mut KvmDirtyGfn,
        dirty_ring_size: usize,
        fetch_index: usize,
        pending_dirty: Vec<u64>,
        sys_ram: *mut u8,
        data_ram: *mut u8,
        data_len: usize,
        mech: Mechanism,
        bitmap: Vec<u64>,
    }

    impl Drop for RawVm {
        fn drop(&mut self) {
            unsafe {
                if !self.dirty_ring.is_null() {
                    munmap(self.dirty_ring.cast::<c_void>(), self.dirty_ring_size);
                }
                munmap(self.kvm_run.cast::<c_void>(), self.kvm_run_size);
                munmap(self.data_ram.cast::<c_void>(), self.data_len);
                munmap(self.sys_ram.cast::<c_void>(), SYS_RAM_SIZE);
            }
        }
    }

    impl RawVm {
        fn new(mech: Mechanism, data_len: usize) -> Self {
            let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), O_RDWR | O_CLOEXEC) };
            assert!(raw_kvm >= 0, "open /dev/kvm failed: errno={}", last_errno());
            let kvm_fd = unsafe { OwnedFd::from_raw_fd(raw_kvm) };

            let vcpu_mmap_size =
                kvm_ioctl(kvm_fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0).unwrap() as usize;
            let raw_vm = kvm_ioctl(kvm_fd.as_raw_fd(), KVM_CREATE_VM, 0).unwrap() as RawFd;
            let vm_fd = unsafe { OwnedFd::from_raw_fd(raw_vm) };

            let _ = kvm_ioctl(vm_fd.as_raw_fd(), KVM_SET_TSS_ADDR, 0xfffb_d000);
            let id_map: u64 = 0xfffb_c000;
            let _ = kvm_ioctl(
                vm_fd.as_raw_fd(),
                KVM_SET_IDENTITY_MAP_ADDR,
                (&raw const id_map) as c_long,
            );

            match mech {
                Mechanism::LegacyBitmap => {}
                Mechanism::ManualClear => {
                    let cap = KvmEnableCap {
                        cap: KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 as u32,
                        flags: 0,
                        args: [KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE, 0, 0, 0],
                        pad: [0; 64],
                    };
                    kvm_ioctl(
                        vm_fd.as_raw_fd(),
                        KVM_ENABLE_CAP,
                        (&raw const cap) as c_long,
                    )
                    .expect("KVM_ENABLE_CAP(KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2)");
                }
                Mechanism::DirtyRing => {
                    let cap = KvmEnableCap {
                        cap: KVM_CAP_DIRTY_LOG_RING as u32,
                        flags: 0,
                        args: [DIRTY_RING_SIZE_BYTES as u64, 0, 0, 0],
                        pad: [0; 64],
                    };
                    kvm_ioctl(
                        vm_fd.as_raw_fd(),
                        KVM_ENABLE_CAP,
                        (&raw const cap) as c_long,
                    )
                    .expect("KVM_ENABLE_CAP(KVM_CAP_DIRTY_LOG_RING)");
                }
            }

            // Slot 0: 2 MiB system RAM (page tables + Ring-0 guest loop).
            let sys_ram = alloc_anon(SYS_RAM_SIZE, false);
            setup_page_tables_and_code(sys_ram, data_len);
            let sys_mem = KvmUserspaceMemoryRegion {
                slot: 0,
                flags: 0,
                guest_phys_addr: 0,
                memory_size: SYS_RAM_SIZE as u64,
                userspace_addr: sys_ram as u64,
            };
            kvm_ioctl(
                vm_fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (&raw const sys_mem) as c_long,
            )
            .expect("register slot 0");

            // Slot 1: Data memslot (256 MiB or 4 GiB, sparse anon + MADV_NOHUGEPAGE).
            let data_ram = alloc_anon(data_len, true);
            let data_mem = KvmUserspaceMemoryRegion {
                slot: DATA_SLOT_ID,
                flags: 0,
                guest_phys_addr: DATA_GPA,
                memory_size: data_len as u64,
                userspace_addr: data_ram as u64,
            };
            kvm_ioctl(
                vm_fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (&raw const data_mem) as c_long,
            )
            .expect("register data slot");

            let raw_vcpu = kvm_ioctl(vm_fd.as_raw_fd(), KVM_CREATE_VCPU, 0).unwrap() as RawFd;
            let vcpu_fd = unsafe { OwnedFd::from_raw_fd(raw_vcpu) };

            // Install supported CPUID so Long Mode (`EFER.LME`) is allowed.
            let mut cpuid_buf = vec![0u64; 1 + 256 * 5];
            cpuid_buf[0] = 256;
            kvm_ioctl(
                kvm_fd.as_raw_fd(),
                KVM_GET_SUPPORTED_CPUID,
                cpuid_buf.as_mut_ptr() as c_long,
            )
            .expect("KVM_GET_SUPPORTED_CPUID");
            kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_CPUID2,
                cpuid_buf.as_ptr() as c_long,
            )
            .expect("KVM_SET_CPUID2");

            let kvm_run = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    vcpu_mmap_size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    vcpu_fd.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(kvm_run, MAP_FAILED);

            let (dirty_ring, dirty_ring_size) = if mech == Mechanism::DirtyRing {
                let ptr = unsafe {
                    mmap(
                        core::ptr::null_mut(),
                        DIRTY_RING_SIZE_BYTES,
                        PROT_READ | PROT_WRITE,
                        MAP_SHARED,
                        vcpu_fd.as_raw_fd(),
                        (KVM_DIRTY_LOG_PAGE_OFFSET * PAGE_SIZE) as i64,
                    )
                };
                assert_ne!(
                    ptr,
                    MAP_FAILED,
                    "mmap dirty ring failed: errno={}",
                    last_errno()
                );
                (ptr.cast::<KvmDirtyGfn>(), DIRTY_RING_SIZE_BYTES)
            } else {
                (core::ptr::null_mut(), 0)
            };

            // Initialize 64-bit long mode Ring-0 sregs.
            let mut sregs = KvmSregs::default();
            kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_GET_SREGS,
                (&raw mut sregs) as c_long,
            )
            .unwrap();
            sregs.cr3 = 0x1000;
            sregs.cr4 = CR4_PAE;
            sregs.cr0 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_PG;
            sregs.efer = EFER_LME | EFER_LMA;
            sregs.cs = KvmSegment {
                base: 0,
                limit: 0xffff_ffff,
                selector: 0x08,
                typ: 0xb,
                present: 1,
                dpl: 0,
                db: 0,
                s: 1,
                l: 1,
                g: 1,
                ..Default::default()
            };
            let data_seg = KvmSegment {
                base: 0,
                limit: 0xffff_ffff,
                selector: 0x10,
                typ: 0x3,
                present: 1,
                dpl: 0,
                db: 1,
                s: 1,
                l: 0,
                g: 1,
                ..Default::default()
            };
            sregs.ds = data_seg;
            sregs.es = data_seg;
            sregs.fs = data_seg;
            sregs.gs = data_seg;
            sregs.ss = data_seg;
            sregs.tr = KvmSegment {
                base: 0,
                limit: 0x67,
                selector: 0x18,
                typ: 0xb,
                present: 1,
                dpl: 0,
                db: 0,
                s: 0,
                l: 0,
                g: 0,
                ..Default::default()
            };
            sregs.ldt = KvmSegment {
                typ: 0x2,
                unusable: 1,
                ..Default::default()
            };
            kvm_ioctl(
                vcpu_fd.as_raw_fd(),
                KVM_SET_SREGS,
                (&raw const sregs) as c_long,
            )
            .unwrap();

            let num_pages = data_len / PAGE_SIZE;
            let bitmap = if mech == Mechanism::DirtyRing {
                Vec::new()
            } else {
                vec![0u64; num_pages.div_ceil(64)]
            };

            Self {
                _kvm_fd: kvm_fd,
                vm_fd,
                vcpu_fd,
                kvm_run: kvm_run.cast::<u8>(),
                kvm_run_size: vcpu_mmap_size,
                dirty_ring,
                dirty_ring_size,
                fetch_index: 0,
                pending_dirty: Vec::new(),
                sys_ram,
                data_ram,
                data_len,
                mech,
                bitmap,
            }
        }

        fn set_dirty_logging(&mut self, enabled: bool) -> f64 {
            let mem = KvmUserspaceMemoryRegion {
                slot: DATA_SLOT_ID,
                flags: if enabled { KVM_MEM_LOG_DIRTY_PAGES } else { 0 },
                guest_phys_addr: DATA_GPA,
                memory_size: self.data_len as u64,
                userspace_addr: self.data_ram as u64,
            };
            let t0 = Instant::now();
            kvm_ioctl(
                self.vm_fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (&raw const mem) as c_long,
            )
            .expect("toggle KVM_MEM_LOG_DIRTY_PAGES");
            t0.elapsed().as_secs_f64() * 1e6
        }

        /// Run the guest write loop: writes `count` pages starting at `DATA_GPA`
        /// with byte stride `stride_bytes`, storing `val`. Returns elapsed microseconds.
        fn run_guest_writes(&mut self, count: u64, stride_bytes: u64, val: u8) -> f64 {
            let regs = KvmRegs {
                rdi: DATA_GPA,
                rsi: count,
                rdx: stride_bytes,
                rcx: val as u64,
                rip: CODE_GPA,
                rflags: 0x2,
                ..Default::default()
            };
            kvm_ioctl(
                self.vcpu_fd.as_raw_fd(),
                KVM_SET_REGS,
                (&raw const regs) as c_long,
            )
            .unwrap();

            let t0 = Instant::now();
            loop {
                kvm_ioctl(self.vcpu_fd.as_raw_fd(), KVM_RUN, 0).expect("KVM_RUN");
                let reason = unsafe {
                    core::ptr::read_volatile(
                        self.kvm_run.add(KVM_RUN_OFF_EXIT_REASON).cast::<u32>(),
                    )
                };
                match reason {
                    KVM_EXIT_IO => break,
                    KVM_EXIT_DIRTY_RING_FULL => {
                        self.harvest_dirty_ring_into_pending();
                    }
                    other => panic!("unexpected KVM exit reason: {other}"),
                }
            }
            t0.elapsed().as_secs_f64() * 1e6
        }

        fn harvest_dirty_ring_into_pending(&mut self) {
            let mut harvested = 0usize;
            loop {
                let (slot_id, offset) = unsafe {
                    let entry = self.dirty_ring.add(self.fetch_index);
                    let flags_atom = AtomicU32::from_ptr(core::ptr::addr_of_mut!((*entry).flags));
                    let flags = flags_atom.load(Ordering::Acquire);
                    if (flags & KVM_DIRTY_GFN_F_MASK) != KVM_DIRTY_GFN_F_DIRTY {
                        break;
                    }
                    let slot_id =
                        core::ptr::read_volatile(core::ptr::addr_of!((*entry).slot)) & 0xffff;
                    let offset = core::ptr::read_volatile(core::ptr::addr_of!((*entry).offset));
                    flags_atom.store(KVM_DIRTY_GFN_F_RESET, Ordering::Release);
                    (slot_id, offset)
                };
                self.fetch_index = (self.fetch_index + 1) & (DIRTY_RING_ENTRIES - 1);
                harvested += 1;
                if slot_id == DATA_SLOT_ID {
                    self.pending_dirty.push(offset);
                }
            }
            if harvested > 0 {
                kvm_ioctl(self.vm_fd.as_raw_fd(), KVM_RESET_DIRTY_RINGS, 0)
                    .expect("KVM_RESET_DIRTY_RINGS");
            }
        }

        /// Drain dirty page offsets for `DATA_SLOT_ID`, returning `(dirty_pages, elapsed_us)`.
        fn take_dirty(&mut self) -> (Vec<u64>, f64) {
            let num_pages = self.data_len / PAGE_SIZE;
            let t0 = Instant::now();
            let pages = match self.mech {
                Mechanism::LegacyBitmap => {
                    let log = KvmDirtyLog {
                        slot: DATA_SLOT_ID,
                        padding1: 0,
                        dirty_bitmap: self.bitmap.as_mut_ptr().cast::<u8>(),
                    };
                    kvm_ioctl(
                        self.vm_fd.as_raw_fd(),
                        KVM_GET_DIRTY_LOG,
                        (&raw const log) as c_long,
                    )
                    .expect("KVM_GET_DIRTY_LOG");
                    collect_bitmap_pages(&self.bitmap, num_pages)
                }
                Mechanism::ManualClear => {
                    let log = KvmDirtyLog {
                        slot: DATA_SLOT_ID,
                        padding1: 0,
                        dirty_bitmap: self.bitmap.as_mut_ptr().cast::<u8>(),
                    };
                    kvm_ioctl(
                        self.vm_fd.as_raw_fd(),
                        KVM_GET_DIRTY_LOG,
                        (&raw const log) as c_long,
                    )
                    .expect("KVM_GET_DIRTY_LOG (manual)");
                    let mut out = Vec::new();
                    let words = self.bitmap.len();
                    let mut w = 0usize;
                    while w < words {
                        if self.bitmap[w] == 0 {
                            w += 1;
                            continue;
                        }
                        let start_w = w;
                        while w < words && self.bitmap[w] != 0 {
                            let base_page = w * 64;
                            let limit = (num_pages - base_page).min(64);
                            let mut bits = self.bitmap[w];
                            if limit < 64 {
                                bits &= (1u64 << limit) - 1;
                            }
                            while bits != 0 {
                                let b = bits.trailing_zeros() as usize;
                                out.push((base_page + b) as u64);
                                bits &= bits - 1;
                            }
                            w += 1;
                        }
                        let first_page = (start_w * 64) as u64;
                        let clear_pages = ((w - start_w) * 64).min(num_pages - start_w * 64) as u32;
                        let clear = KvmClearDirtyLog {
                            slot: DATA_SLOT_ID,
                            num_pages: clear_pages,
                            first_page,
                            dirty_bitmap: unsafe {
                                self.bitmap.as_mut_ptr().add(start_w).cast::<u8>()
                            },
                        };
                        kvm_ioctl(
                            self.vm_fd.as_raw_fd(),
                            KVM_CLEAR_DIRTY_LOG,
                            (&raw const clear) as c_long,
                        )
                        .expect("KVM_CLEAR_DIRTY_LOG");
                    }
                    out
                }
                Mechanism::DirtyRing => {
                    self.harvest_dirty_ring_into_pending();
                    let mut out = core::mem::take(&mut self.pending_dirty);
                    out.sort_unstable();
                    out.dedup();
                    out
                }
            };
            let elapsed_us = t0.elapsed().as_secs_f64() * 1e6;
            (pages, elapsed_us)
        }
    }

    fn collect_bitmap_pages(bitmap: &[u64], num_pages: usize) -> Vec<u64> {
        let mut out = Vec::new();
        for (w, &word) in bitmap.iter().enumerate() {
            if word == 0 {
                continue;
            }
            let base_page = w * 64;
            let limit = (num_pages - base_page).min(64);
            let mut bits = word;
            if limit < 64 {
                bits &= (1u64 << limit) - 1;
            }
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                out.push((base_page + b) as u64);
                bits &= bits - 1;
            }
        }
        out
    }

    fn setup_page_tables_and_code(sys_ram: *mut u8, data_len: usize) {
        // Layout inside Slot 0:
        // 0x1000: PML4
        // 0x2000: PDPT
        // 0x3000: PD for 0..1 GiB (maps 0..2 MiB with 2 MiB PDE)
        // 0x4000..0x8000: 4 PDs for 4 GiB..8 GiB (maps up to 4 GiB of data_ram with 2 MiB PDEs)
        // 0x10000: Guest code
        let write_pte = |page_off: usize, idx: usize, val: u64| unsafe {
            let p = sys_ram.add(page_off).cast::<u64>().add(idx);
            core::ptr::write(p, val);
        };

        // PML4[0] -> PDPT at 0x2000
        write_pte(0x1000, 0, 0x2000 | PTE_PRESENT | PTE_WRITABLE);
        // PDPT[0] -> PD at 0x3000 (0..1 GiB)
        write_pte(0x2000, 0, 0x3000 | PTE_PRESENT | PTE_WRITABLE);
        // PD[0] -> 2 MiB identity page at GPA 0
        write_pte(0x3000, 0, PTE_PRESENT | PTE_WRITABLE | PDE_PS);

        // Map `data_len` starting at GPA 4 GiB (PDPT indices 4..8).
        let num_2m = data_len / (HUGE_PAGE_SIZE as usize);
        let num_pds = num_2m.div_ceil(512);
        assert!(num_pds <= 4, "data_len must be <= 4 GiB");
        for pd_i in 0..num_pds {
            let pd_gpa = 0x4000u64 + (pd_i as u64) * PAGE_SIZE_U64;
            write_pte(0x2000, 4 + pd_i, pd_gpa | PTE_PRESENT | PTE_WRITABLE);
            let entries = (num_2m - pd_i * 512).min(512);
            for e in 0..entries {
                let gpa = DATA_GPA + ((pd_i * 512 + e) as u64) * HUGE_PAGE_SIZE;
                write_pte(
                    pd_gpa as usize,
                    e,
                    gpa | PTE_PRESENT | PTE_WRITABLE | PDE_PS,
                );
            }
        }

        // Guest code at 0x10000:
        //   test rsi, rsi        ; 48 85 f6
        //   jz done (+10 bytes)  ; 74 0a
        // loop:
        //   mov [rdi], cl        ; 88 0f
        //   add rdi, rdx         ; 48 01 d7
        //   dec rsi              ; 48 ff ce
        //   jnz loop (-10 bytes) ; 75 f6
        // done:
        //   out 0x80, al         ; e6 80
        //   hlt                  ; f4
        let code: [u8; 18] = [
            0x48, 0x85, 0xf6, // test rsi, rsi
            0x74, 0x0a, // jz +10
            0x88, 0x0f, // mov [rdi], cl
            0x48, 0x01, 0xd7, // add rdi, rdx
            0x48, 0xff, 0xce, // dec rsi
            0x75, 0xf6, // jnz -10
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        unsafe {
            core::ptr::copy_nonoverlapping(
                code.as_ptr(),
                sys_ram.add(CODE_GPA as usize),
                code.len(),
            );
        }
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn bench_cell(mech: Mechanism, data_len: usize, pre_touch_all: bool, dirty_count: usize) {
        let num_pages = data_len / PAGE_SIZE;
        let stride_pages = num_pages.checked_div(dirty_count).unwrap_or(1).max(1);
        let stride_bytes = (stride_pages as u64) * PAGE_SIZE_U64;

        let expected: Vec<u64> = (0..dirty_count)
            .map(|i| (i * stride_pages) as u64)
            .collect();

        let mut vm = RawVm::new(mech, data_len);

        // Pre-touch pages BEFORE enabling dirty tracking so NPT/EPT SPTEs exist.
        if pre_touch_all {
            vm.run_guest_writes(num_pages as u64, PAGE_SIZE_U64, 0xaa);
        } else if dirty_count > 0 {
            vm.run_guest_writes(dirty_count as u64, stride_bytes, 0xaa);
        }

        let enable_us = vm.set_dirty_logging(true);

        // Verify exact dirty-since-enable semantics: clean take_dirty right after enable must be empty!
        let (initial_dirty, _) = vm.take_dirty();
        assert!(
            initial_dirty.is_empty(),
            "{}: expected 0 dirty pages immediately after enable, got {}",
            mech.name(),
            initial_dirty.len()
        );

        let warmup = 2usize;
        let iters = if dirty_count >= 4096 { 10 } else { 20 };

        let mut take_samples = Vec::with_capacity(iters);
        let mut guest_samples = Vec::with_capacity(iters);

        for iter in 0..(warmup + iters) {
            let val = ((iter + 1) & 0xff) as u8;
            let guest_us = if dirty_count > 0 {
                vm.run_guest_writes(dirty_count as u64, stride_bytes, val)
            } else {
                0.0
            };
            let (dirty, take_us) = vm.take_dirty();
            assert_eq!(
                dirty,
                expected,
                "{} mismatch (size={} MiB, dirty_count={}, iter={}): got {} pages, expected {}",
                mech.name(),
                data_len / (1024 * 1024),
                dirty_count,
                iter,
                dirty.len(),
                expected.len()
            );
            if iter >= warmup {
                guest_samples.push(guest_us);
                take_samples.push(take_us);
            }
        }

        take_samples.sort_by(|a, b| a.total_cmp(b));
        guest_samples.sort_by(|a, b| a.total_cmp(b));

        let label = if pre_touch_all {
            format!("{}MiB(pre)", data_len / (1024 * 1024))
        } else {
            format!("{}MiB", data_len / (1024 * 1024))
        };

        println!(
            "{:<24} | {:<11} | {:>5} | {:>9.1} | {:>9.1} | {:>9.1} | {:>9.1}",
            mech.name(),
            label,
            dirty_count,
            enable_us,
            percentile(&take_samples, 0.50),
            percentile(&take_samples, 0.95),
            percentile(&guest_samples, 0.50),
        );
    }

    pub fn run() {
        let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw_kvm < 0 {
            eprintln!(
                "/dev/kvm unavailable (errno={}); skipping benchmark",
                last_errno()
            );
            return;
        }
        let kvm_fd = unsafe { OwnedFd::from_raw_fd(raw_kvm) };
        let api = kvm_ioctl(kvm_fd.as_raw_fd(), KVM_GET_API_VERSION, 0).unwrap_or(-1);
        let manual_cap = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2,
        )
        .unwrap_or(0);
        let ring_cap = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_DIRTY_LOG_RING,
        )
        .unwrap_or(0);
        let ring_acq_rel = kvm_ioctl(
            kvm_fd.as_raw_fd(),
            KVM_CHECK_EXTENSION,
            KVM_CAP_DIRTY_LOG_RING_ACQ_REL,
        )
        .unwrap_or(0);
        drop(kvm_fd);

        println!("=== KVM Dirty-Page Tracking Benchmark (x86-64) ===");
        println!(
            "KVM API={api} | MANUAL_DIRTY_LOG_PROTECT2={manual_cap:#x} | DIRTY_LOG_RING={ring_cap} bytes | DIRTY_LOG_RING_ACQ_REL={ring_acq_rel}"
        );
        println!();
        println!(
            "{:<24} | {:<11} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9}",
            "mechanism", "slot", "dirty", "enable_us", "take_p50", "take_p95", "write_p50"
        );
        println!("{}", "-".repeat(92));

        let mut mechs = vec![Mechanism::LegacyBitmap];
        if (manual_cap as u64 & KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE) != 0 {
            mechs.push(Mechanism::ManualClear);
        }
        if ring_cap >= DIRTY_RING_SIZE_BYTES as c_long {
            mechs.push(Mechanism::DirtyRing);
        }

        let configs: &[(usize, bool)] = &[
            (256 * 1024 * 1024, false),
            (256 * 1024 * 1024, true),
            (4 * 1024 * 1024 * 1024, false),
        ];
        let dirty_counts: &[usize] = &[0, 1, 64, 4096];

        for &(size, pre_touch) in configs {
            for &dirty_count in dirty_counts {
                for &mech in &mechs {
                    bench_cell(mech, size, pre_touch, dirty_count);
                }
                println!("{}", "-".repeat(92));
            }
        }

        bench_kvm_platform_before_after(configs, dirty_counts);
    }

    /// Before/after `KvmPlatform::take_dirty()` comparison:
    /// `KvmDirtyMode::LegacyBitmap` (before) vs `KvmDirtyMode::DirtyRing` (after, default).
    fn bench_kvm_platform_before_after(configs: &[(usize, bool)], dirty_counts: &[usize]) {
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::X86_64;
        use rvisor_kernel_core::{
            Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, VcpuConfig, VcpuId,
        };
        use rvisor_kernel_platform::{KvmDirtyMode, KvmPlatform, LinuxHost};

        // Ring-3 guest loop: writes `rsi` pages at `rdi` with stride `rdx` (byte `cl`),
        // then exits via `syscall` (SYS_getpid = 39).
        const CODE: [u8; 23] = [
            0x48, 0x85, 0xf6, // test rsi, rsi
            0x74, 0x0a, // jz +10
            0x88, 0x0f, // mov [rdi], cl
            0x48, 0x01, 0xd7, // add rdi, rdx
            0x48, 0xff, 0xce, // dec rsi
            0x75, 0xf6, // jnz -10
            0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
            0x0f, 0x05, // syscall
            0x90, // nop
        ];

        let probe_host = LinuxHost::new();
        let Ok(probe) = KvmPlatform::with_registry(probe_host.registry()) else {
            return;
        };
        let default_mode = probe.dirty_mode();
        drop(probe);

        println!();
        println!("=== KvmPlatform::take_dirty() Before/After (default={default_mode:?}) ===");
        println!(
            "{:<24} | {:<11} | {:>5} | {:>9} | {:>9} | {:>9} | {:>9}",
            "KvmPlatform mode", "slot", "dirty", "enable_us", "take_p50", "take_p95", "write_p50"
        );
        println!("{}", "-".repeat(92));

        let mut modes = vec![KvmDirtyMode::LegacyBitmap];
        if default_mode == KvmDirtyMode::DirtyRing {
            modes.push(KvmDirtyMode::DirtyRing);
        }

        let code_va = 0x0040_0000u64;
        let data_va = 0x1_0000_0000u64; // 4 GiB, 2 MiB-aligned

        for &(data_len, pre_touch_all) in configs {
            let num_pages = data_len / PAGE_SIZE;
            for &dirty_count in dirty_counts {
                let stride_pages = num_pages.checked_div(dirty_count).unwrap_or(1).max(1);
                let stride_bytes = (stride_pages as u64) * PAGE_SIZE_U64;
                let expected: Vec<u64> = (0..dirty_count)
                    .map(|i| (i * stride_pages) as u64)
                    .collect();

                for &mode in &modes {
                    let host = LinuxHost::new();
                    let kvm = KvmPlatform::with_registry_and_dirty_mode(host.registry(), mode)
                        .expect("KvmPlatform");
                    let code_reg = host.alloc_backing(PAGE_SIZE).expect("alloc code");
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            CODE.as_ptr(),
                            code_reg.base as *mut u8,
                            CODE.len(),
                        );
                    }
                    let data_reg = host.alloc_backing(data_len).expect("alloc data");

                    let space = kvm.new_address_space().expect("space");
                    let vcpu = kvm
                        .new_vcpu(&VcpuConfig {
                            id: VcpuId(0),
                            ..Default::default()
                        })
                        .expect("vcpu");
                    kvm.map(
                        space,
                        GuestRange::new(code_va, PAGE_SIZE_U64),
                        MapSource::Extents(ExtentRun {
                            region: code_reg.id,
                            offset: 0,
                            len: PAGE_SIZE_U64,
                        }),
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map code");
                    kvm.map(
                        space,
                        GuestRange::new(data_va, data_len as u64),
                        MapSource::Extents(ExtentRun {
                            region: data_reg.id,
                            offset: 0,
                            len: data_len as u64,
                        }),
                        Prot::READ.union(Prot::WRITE),
                    )
                    .expect("map data");

                    // Warm up code page + target data pages before enabling dirty tracking.
                    let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
                    if pre_touch_all {
                        warm.rdi = data_va;
                        warm.rsi = num_pages as u64;
                        warm.rdx = PAGE_SIZE_U64;
                        warm.rcx = 0xaa;
                    } else if dirty_count > 0 {
                        warm.rdi = data_va;
                        warm.rsi = dirty_count as u64;
                        warm.rdx = stride_bytes;
                        warm.rcx = 0xaa;
                    } else {
                        warm.rsi = 0;
                    }
                    assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

                    let t_en = Instant::now();
                    kvm.set_dirty_tracking(true).expect("enable dirty");
                    let enable_us = t_en.elapsed().as_secs_f64() * 1e6;

                    let init = kvm.take_dirty().expect("initial take_dirty");
                    assert!(
                        init.ranges.is_empty(),
                        "{mode:?}: expected empty initial take_dirty, got {:?}",
                        init.ranges
                    );

                    let warmup = 2usize;
                    let iters = if dirty_count >= 4096 { 10 } else { 20 };
                    let mut take_samples = Vec::with_capacity(iters);
                    let mut guest_samples = Vec::with_capacity(iters);

                    for iter in 0..(warmup + iters) {
                        let guest_us = if dirty_count > 0 {
                            let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
                            regs.rdi = data_va;
                            regs.rsi = dirty_count as u64;
                            regs.rdx = stride_bytes;
                            regs.rcx = ((iter + 1) & 0xff) as u64;
                            let t0 = Instant::now();
                            assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
                            t0.elapsed().as_secs_f64() * 1e6
                        } else {
                            0.0
                        };

                        let t1 = Instant::now();
                        let dirty = kvm.take_dirty().expect("take_dirty");
                        let take_us = t1.elapsed().as_secs_f64() * 1e6;

                        let mut got = Vec::with_capacity(dirty_count);
                        for r in &dirty.ranges {
                            assert_eq!(r.region, data_reg.id, "{mode:?}: unexpected dirty region");
                            for p in r.page_offset..(r.page_offset + r.page_count) {
                                got.push(p);
                            }
                        }
                        assert_eq!(
                            got,
                            expected,
                            "{mode:?} KvmPlatform mismatch (size={} MiB, dirty={dirty_count})",
                            data_len / (1024 * 1024)
                        );

                        if iter >= warmup {
                            guest_samples.push(guest_us);
                            take_samples.push(take_us);
                        }
                    }

                    take_samples.sort_by(|a, b| a.total_cmp(b));
                    guest_samples.sort_by(|a, b| a.total_cmp(b));

                    let mode_label = match mode {
                        KvmDirtyMode::LegacyBitmap => "KvmPlatform(legacy)",
                        KvmDirtyMode::DirtyRing => "KvmPlatform(dirty_ring)",
                        KvmDirtyMode::Auto => "KvmPlatform(auto)",
                    };
                    let slot_label = if pre_touch_all {
                        format!("{}MiB(pre)", data_len / (1024 * 1024))
                    } else {
                        format!("{}MiB", data_len / (1024 * 1024))
                    };
                    println!(
                        "{:<24} | {:<11} | {:>5} | {:>9.1} | {:>9.1} | {:>9.1} | {:>9.1}",
                        mode_label,
                        slot_label,
                        dirty_count,
                        enable_us,
                        percentile(&take_samples, 0.50),
                        percentile(&take_samples, 0.95),
                        percentile(&guest_samples, 0.50),
                    );

                    kvm.set_dirty_tracking(false).expect("disable dirty");
                    kvm.destroy_vcpu(vcpu).expect("destroy vcpu");
                    kvm.destroy_address_space(space).expect("destroy space");
                    host.release_region(data_reg.id).expect("release data");
                    host.release_region(code_reg.id).expect("release code");
                }
                println!("{}", "-".repeat(92));
            }
        }
    }
}
