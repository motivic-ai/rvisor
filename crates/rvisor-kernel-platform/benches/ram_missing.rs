//! Per-page first-touch latency benchmark for missing guest RAM resolution.
//!
//! Compares, in one invocation with alternating and reversed arm order across
//! rounds, touching `N` 4 KiB pages (default 4096) from a 64-bit KVM guest and
//! from a monitor accessor:
//!   (a) `baseline_private`: privately mapped piece already in page cache;
//!   (b) `uffd_fill_4k`: `userfaultfd` missing watch resolved by `GuestRam::fill`;
//!   (c) `uffd_map_piece_4k` and `uffd_map_piece_256k`: `userfaultfd` missing
//!       watch resolved by `GuestRam::map_piece` (also reports `/proc/self/maps`
//!       line count before unmapping);
//!   (d) `kvm_exit_4k`: `KVM_X86_SW_PROTECTED_VM` + `KVM_SET_MEMORY_ATTRIBUTES`
//!       (`PRIVATE`) -> `KVM_EXIT_MEMORY_FAULT` (guest only).
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench ram_missing`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("ram_missing benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use core::ffi::{c_int, c_long, c_void};
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use rvisor_kernel_arch::x86_64::PAGE_SIZE;
    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::kvm::x86_64::{
        X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
    };
    use rvisor_kernel_platform::{GuestRam, Kvm, MachineArch, VmExit};

    const PAGE: usize = PAGE_SIZE as usize;
    const DEFAULT_PAGES: usize = 4096;
    const DEFAULT_ROUNDS: usize = 12;
    const UNIT_256K: u64 = 256 * 1024;

    const CODE_GPA: u64 = 0x1000;
    const PML4_GPA: u64 = 0x2000;
    const PDPT_GPA: u64 = 0x3000;
    const PD_GPA: u64 = 0x4000;
    const GDT_GPA: u64 = 0x5000;
    const STACK_TOP: u64 = 0x7000;
    const DATA_BASE: u64 = 0x0020_0000; // 2 MiB

    const SYS_IOCTL: c_long = 16;
    const KVM_CREATE_VM: c_long = 0xae01;
    const KVM_CHECK_EXTENSION: c_long = 0xae03;
    const KVM_GET_VCPU_MMAP_SIZE: c_long = 0xae04;
    const KVM_GET_SUPPORTED_CPUID: c_long = 0xc008_ae05;
    const KVM_CREATE_VCPU: c_long = 0xae41;
    const KVM_SET_USER_MEMORY_REGION: c_long = 0x4020_ae46;
    const KVM_SET_MEMORY_ATTRIBUTES: c_long = 0x4020_aed2;
    const KVM_RUN: c_long = 0xae80;
    const KVM_SET_REGS: c_long = 0x4090_ae82;
    const KVM_GET_SREGS: c_long = 0x8138_ae83;
    const KVM_SET_SREGS: c_long = 0x4138_ae84;
    const KVM_SET_CPUID2: c_long = 0x4008_ae90;
    const KVM_CAP_MEMORY_FAULT_INFO: c_long = 232;
    const KVM_CAP_MEMORY_ATTRIBUTES: c_long = 233;
    const KVM_CAP_VM_TYPES: c_long = 235;
    const KVM_X86_SW_PROTECTED_VM: c_long = 1;
    const KVM_MEMORY_ATTRIBUTE_PRIVATE: u64 = 1 << 3;
    const KVM_EXIT_IO: u32 = 2;
    const KVM_EXIT_MEMORY_FAULT: u32 = 39;

    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 0x01;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    unsafe extern "C" {
        fn open(pathname: *const core::ffi::c_char, flags: c_int, ...) -> c_int;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn syscall(num: c_long, ...) -> c_long;
    }

    #[repr(C)]
    struct KvmUserspaceMemoryRegion {
        slot: u32,
        flags: u32,
        guest_phys_addr: u64,
        memory_size: u64,
        userspace_addr: u64,
    }

    #[repr(C)]
    struct KvmMemoryAttributes {
        address: u64,
        size: u64,
        attributes: u64,
        flags: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct KvmSegment {
        base: u64,
        limit: u32,
        selector: u16,
        type_: u8,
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
    #[derive(Clone, Copy, Default)]
    struct KvmDtable {
        base: u64,
        limit: u16,
        padding: [u16; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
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

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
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

    struct RawMap(*mut u8, usize);
    impl Drop for RawMap {
        fn drop(&mut self) {
            // SAFETY: `(self.0, self.1)` came from a successful `mmap`.
            unsafe {
                let _ = munmap(self.0.cast(), self.1);
            }
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("rvisor-{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Copy)]
    enum Arm {
        GuestBaseline,
        GuestUffdFill4k,
        GuestUffdMap4k,
        GuestUffdMap256k,
        GuestKvmExit4k,
        MonitorBaseline,
        MonitorUffdFill4k,
        MonitorUffdMap4k,
        MonitorUffdMap256k,
    }

    impl Arm {
        const ALL: [Arm; 9] = [
            Arm::GuestBaseline,
            Arm::GuestUffdFill4k,
            Arm::GuestUffdMap4k,
            Arm::GuestUffdMap256k,
            Arm::GuestKvmExit4k,
            Arm::MonitorBaseline,
            Arm::MonitorUffdFill4k,
            Arm::MonitorUffdMap4k,
            Arm::MonitorUffdMap256k,
        ];

        fn idx(self) -> usize {
            self as usize
        }

        fn actor(self) -> &'static str {
            match self {
                Arm::GuestBaseline
                | Arm::GuestUffdFill4k
                | Arm::GuestUffdMap4k
                | Arm::GuestUffdMap256k
                | Arm::GuestKvmExit4k => "guest",
                Arm::MonitorBaseline
                | Arm::MonitorUffdFill4k
                | Arm::MonitorUffdMap4k
                | Arm::MonitorUffdMap256k => "monitor",
            }
        }

        fn name(self) -> &'static str {
            match self {
                Arm::GuestBaseline | Arm::MonitorBaseline => "baseline_private",
                Arm::GuestUffdFill4k | Arm::MonitorUffdFill4k => "uffd_fill_4k",
                Arm::GuestUffdMap4k | Arm::MonitorUffdMap4k => "uffd_map_piece_4k",
                Arm::GuestUffdMap256k | Arm::MonitorUffdMap256k => "uffd_map_piece_256k",
                Arm::GuestKvmExit4k => "kvm_exit_4k",
            }
        }

        fn records_maps(self) -> bool {
            matches!(
                self,
                Arm::GuestUffdMap4k
                    | Arm::GuestUffdMap256k
                    | Arm::MonitorUffdMap4k
                    | Arm::MonitorUffdMap256k
            )
        }
    }

    struct Sample {
        ns_per_page: f64,
        faults: u64,
        maps_lines: Option<usize>,
        file_pmd_kb: u64,
    }

    fn read_loadavg() -> String {
        fs::read_to_string("/proc/loadavg")
            .ok()
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|| "unavailable".to_string())
    }

    /// How much of the process's file mappings the host maps with 2 MiB entries.
    fn file_pmd_mapped_kb() -> u64 {
        fs::read_to_string("/proc/self/smaps_rollup")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("FilePmdMapped:"))
                    .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            })
            .unwrap_or(0)
    }

    fn count_maps_lines() -> usize {
        fs::read_to_string("/proc/self/maps")
            .expect("read /proc/self/maps")
            .lines()
            .count()
    }

    /// 64-bit guest code that signals warm-up on port 0x81, reads one byte from
    /// each of `pages` consecutive 4 KiB pages starting at `DATA_BASE`, writes
    /// the low byte of their sum to port 0x80, and halts.
    fn build_guest_code(pages: u32) -> Vec<u8> {
        let mut code = Vec::with_capacity(40);
        // mov al, 1; out 0x81, al
        code.extend_from_slice(&[0xb0, 0x01, 0xe6, 0x81]);
        // mov esi, DATA_BASE
        code.push(0xbe);
        code.extend_from_slice(&(DATA_BASE as u32).to_le_bytes());
        // mov ecx, pages
        code.push(0xb9);
        code.extend_from_slice(&pages.to_le_bytes());
        // xor eax, eax
        code.extend_from_slice(&[0x31, 0xc0]);
        // loop:
        // movzx edx, byte ptr [rsi]
        code.extend_from_slice(&[0x0f, 0xb6, 0x16]);
        // add eax, edx
        code.extend_from_slice(&[0x01, 0xd0]);
        // add rsi, 0x1000
        code.extend_from_slice(&[0x48, 0x81, 0xc6, 0x00, 0x10, 0x00, 0x00]);
        // dec rcx
        code.extend_from_slice(&[0x48, 0xff, 0xc9]);
        // jnz loop (-17 bytes)
        code.extend_from_slice(&[0x75, 0xef]);
        // out 0x80, al; hlt
        code.extend_from_slice(&[0xe6, 0x80, 0xf4]);
        code
    }

    fn write_long_mode_tables_to_ram(ram: &GuestRam) -> X86_64LongMode {
        const PTE_P: u64 = 1 << 0;
        const PTE_RW: u64 = 1 << 1;
        const PTE_PS: u64 = 1 << 7;

        let mut pml4 = [0u8; PAGE];
        pml4[0..8].copy_from_slice(&(PDPT_GPA | PTE_P | PTE_RW).to_le_bytes());
        ram.write(PML4_GPA, &pml4).expect("write pml4");

        let mut pdpt = [0u8; PAGE];
        pdpt[0..8].copy_from_slice(&(PD_GPA | PTE_P | PTE_RW).to_le_bytes());
        ram.write(PDPT_GPA, &pdpt).expect("write pdpt");

        let mut pd = [0u8; PAGE];
        for i in 0..512u64 {
            let entry = (i << 21) | PTE_P | PTE_RW | PTE_PS;
            let off = (i as usize) * 8;
            pd[off..off + 8].copy_from_slice(&entry.to_le_bytes());
        }
        ram.write(PD_GPA, &pd).expect("write pd");

        let gdt_entries: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
        let mut gdt = [0u8; 32];
        for (i, entry) in gdt_entries.iter().enumerate() {
            gdt[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
        }
        ram.write(GDT_GPA, &gdt).expect("write gdt");

        X86_64LongMode {
            cr3: PML4_GPA,
            gdt_base: GDT_GPA,
            gdt_limit: (gdt.len() - 1) as u16,
            rsp: STACK_TOP,
        }
    }

    /// Writes the identical long-mode tables and guest code into a raw buffer
    /// used by the `KVM_X86_SW_PROTECTED_VM` arm.
    ///
    /// # Safety
    /// `base` must point to a writable mapping of at least `DATA_BASE` bytes.
    unsafe fn write_long_mode_tables_raw(base: *mut u8, code: &[u8]) {
        const PTE_P: u64 = 1 << 0;
        const PTE_RW: u64 = 1 << 1;
        const PTE_PS: u64 = 1 << 7;

        let mut pml4 = [0u8; PAGE];
        pml4[0..8].copy_from_slice(&(PDPT_GPA | PTE_P | PTE_RW).to_le_bytes());
        let mut pdpt = [0u8; PAGE];
        pdpt[0..8].copy_from_slice(&(PD_GPA | PTE_P | PTE_RW).to_le_bytes());
        let mut pd = [0u8; PAGE];
        for i in 0..512u64 {
            let entry = (i << 21) | PTE_P | PTE_RW | PTE_PS;
            let off = (i as usize) * 8;
            pd[off..off + 8].copy_from_slice(&entry.to_le_bytes());
        }
        let gdt_entries: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
        let mut gdt = [0u8; 32];
        for (i, entry) in gdt_entries.iter().enumerate() {
            gdt[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
        }
        // SAFETY: caller guarantees `base` covers `[0..DATA_BASE)`.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), base.add(CODE_GPA as usize), code.len());
            core::ptr::copy_nonoverlapping(pml4.as_ptr(), base.add(PML4_GPA as usize), PAGE);
            core::ptr::copy_nonoverlapping(pdpt.as_ptr(), base.add(PDPT_GPA as usize), PAGE);
            core::ptr::copy_nonoverlapping(pd.as_ptr(), base.add(PD_GPA as usize), PAGE);
            core::ptr::copy_nonoverlapping(gdt.as_ptr(), base.add(GDT_GPA as usize), gdt.len());
        }
    }

    fn probe_sw_protected_vm() -> Result<(OwnedFd, usize), String> {
        // SAFETY: static path for `/dev/kvm`.
        let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), 2 | 0x80000) };
        if raw_kvm < 0 {
            return Err("/dev/kvm unavailable".to_string());
        }
        // SAFETY: fresh owned fd from `open`.
        let kvm = unsafe { OwnedFd::from_raw_fd(raw_kvm) };
        // SAFETY: `KVM_CHECK_EXTENSION` takes integer capability IDs.
        let cap_mf = unsafe {
            syscall(
                SYS_IOCTL,
                kvm.as_raw_fd() as c_long,
                KVM_CHECK_EXTENSION,
                KVM_CAP_MEMORY_FAULT_INFO,
            )
        };
        // SAFETY: `KVM_CHECK_EXTENSION` takes integer capability IDs.
        let cap_vm_types = unsafe {
            syscall(
                SYS_IOCTL,
                kvm.as_raw_fd() as c_long,
                KVM_CHECK_EXTENSION,
                KVM_CAP_VM_TYPES,
            )
        };
        if cap_mf <= 0 || (cap_vm_types & (1 << KVM_X86_SW_PROTECTED_VM)) == 0 {
            return Err(format!(
                "kernel lacks KVM_CAP_MEMORY_FAULT_INFO ({cap_mf}) or KVM_X86_SW_PROTECTED_VM (vm_types=0x{cap_vm_types:x})"
            ));
        }
        // SAFETY: `KVM_CREATE_VM` probe for `KVM_X86_SW_PROTECTED_VM`.
        let vm_raw = unsafe {
            syscall(
                SYS_IOCTL,
                kvm.as_raw_fd() as c_long,
                KVM_CREATE_VM,
                KVM_X86_SW_PROTECTED_VM,
            )
        };
        if vm_raw < 0 {
            return Err(format!(
                "KVM_CREATE_VM(SW_PROTECTED_VM) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: fresh owned VM fd.
        let vm = unsafe { OwnedFd::from_raw_fd(vm_raw as c_int) };
        // SAFETY: `KVM_CHECK_EXTENSION` on VM fd.
        let vm_attrs = unsafe {
            syscall(
                SYS_IOCTL,
                vm.as_raw_fd() as c_long,
                KVM_CHECK_EXTENSION,
                KVM_CAP_MEMORY_ATTRIBUTES,
            )
        };
        if (vm_attrs as u64 & KVM_MEMORY_ATTRIBUTE_PRIVATE) == 0 {
            return Err(format!(
                "SW_PROTECTED_VM lacks KVM_MEMORY_ATTRIBUTE_PRIVATE (0x{vm_attrs:x})"
            ));
        }
        // SAFETY: `KVM_GET_VCPU_MMAP_SIZE` takes 0.
        let run_sz = unsafe {
            syscall(
                SYS_IOCTL,
                kvm.as_raw_fd() as c_long,
                KVM_GET_VCPU_MMAP_SIZE,
                0 as c_long,
            )
        } as usize;
        Ok((kvm, run_sz))
    }

    struct BenchCtx {
        kvm: Kvm,
        raw_kvm: Option<(OwnedFd, usize)>,
        sw_vm_skip_reason: Option<String>,
        pages: usize,
        data_bytes: u64,
        total_ram: u64,
        expected_sum: u8,
        guest_code: Vec<u8>,
        source_buf: Arc<Vec<u8>>,
        backing_file: Arc<File>,
        _tmp: TempDir,
    }

    fn run_guest_arm(ctx: &BenchCtx, arm: Arm) -> Option<Sample> {
        if matches!(arm, Arm::GuestKvmExit4k) {
            return run_guest_kvm_exit_arm(ctx);
        }

        let ram = Arc::new(GuestRam::reserve(ctx.total_ram).expect("reserve"));
        let long_mode = write_long_mode_tables_to_ram(&ram);
        ram.write(CODE_GPA, &ctx.guest_code).expect("write code");

        let faults = Arc::new(AtomicU64::new(0));
        let watch = match arm {
            Arm::GuestBaseline => {
                ram.map_piece(DATA_BASE, ctx.backing_file.as_fd(), 0, ctx.data_bytes)
                    .expect("baseline map_piece");
                None
            }
            Arm::GuestUffdFill4k => {
                let ram_cb = Arc::clone(&ram);
                let src_cb = Arc::clone(&ctx.source_buf);
                let faults_cb = Arc::clone(&faults);
                Some(
                    ram.watch_missing(&[(DATA_BASE, ctx.data_bytes)], move |off, len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = (off - DATA_BASE) as usize;
                        ram_cb.fill(off, &src_cb[rel..rel + len as usize])
                    })
                    .expect("watch_missing fill"),
                )
            }
            Arm::GuestUffdMap4k => {
                let ram_cb = Arc::clone(&ram);
                let file_cb = Arc::clone(&ctx.backing_file);
                let faults_cb = Arc::clone(&faults);
                Some(
                    ram.watch_missing(&[(DATA_BASE, ctx.data_bytes)], move |off, len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = off - DATA_BASE;
                        ram_cb.map_piece(off, file_cb.as_fd(), rel, len)
                    })
                    .expect("watch_missing map 4k"),
                )
            }
            Arm::GuestUffdMap256k => {
                let ram_cb = Arc::clone(&ram);
                let file_cb = Arc::clone(&ctx.backing_file);
                let faults_cb = Arc::clone(&faults);
                let data_bytes = ctx.data_bytes;
                Some(
                    ram.watch_missing(&[(DATA_BASE, data_bytes)], move |off, _len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = (off - DATA_BASE) & !(UNIT_256K - 1);
                        let unit_len = UNIT_256K.min(data_bytes - rel);
                        ram_cb.map_piece(DATA_BASE + rel, file_cb.as_fd(), rel, unit_len)
                    })
                    .expect("watch_missing map 256k"),
                )
            }
            _ => unreachable!(),
        };

        let machine = X86_64::build(&ctx.kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: CODE_GPA,
                rsi: 0,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        // Warm-up: bring code, GDT, and page tables into EPT before starting the clock.
        assert_eq!(
            machine.vcpus[0].run().expect("warmup run"),
            VmExit::Pio {
                port: 0x81,
                size: 1,
                write: true,
                data: [1, 0, 0, 0],
            }
        );

        let start = Instant::now();
        let exit = machine.vcpus[0].run().expect("timed run");
        let elapsed = start.elapsed();

        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [ctx.expected_sum, 0, 0, 0],
            }
        );

        let maps_lines = if arm.records_maps() {
            Some(count_maps_lines())
        } else {
            None
        };
        let file_pmd_kb = file_pmd_mapped_kb();

        if let Some(w) = watch {
            w.stop().expect("watch stop");
        }
        drop(machine);
        drop(ram);

        Some(Sample {
            ns_per_page: elapsed.as_nanos() as f64 / ctx.pages as f64,
            faults: faults.load(Ordering::Relaxed),
            maps_lines,
            file_pmd_kb,
        })
    }

    fn run_guest_kvm_exit_arm(ctx: &BenchCtx) -> Option<Sample> {
        let (kvm, run_sz) = ctx.raw_kvm.as_ref()?;
        // SAFETY: valid kvm fd and `KVM_X86_SW_PROTECTED_VM`.
        let vm_raw = unsafe {
            syscall(
                SYS_IOCTL,
                kvm.as_raw_fd() as c_long,
                KVM_CREATE_VM,
                KVM_X86_SW_PROTECTED_VM,
            )
        };
        assert!(vm_raw >= 0, "KVM_CREATE_VM(SW_PROTECTED_VM) failed");
        // SAFETY: fresh owned VM fd.
        let vm = unsafe { OwnedFd::from_raw_fd(vm_raw as c_int) };

        let total = ctx.total_ram as usize;
        // SAFETY: private anonymous RAM mapping.
        let ram_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                total,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ram_ptr, MAP_FAILED);
        let ram = RawMap(ram_ptr.cast(), total);

        // SAFETY: `ram` has `total >= DATA_BASE` writable bytes.
        unsafe { write_long_mode_tables_raw(ram.0, &ctx.guest_code) };

        let region = KvmUserspaceMemoryRegion {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: ctx.total_ram,
            userspace_addr: ram.0 as u64,
        };
        // SAFETY: valid vm fd and `region`.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vm.as_raw_fd() as c_long,
                    KVM_SET_USER_MEMORY_REGION,
                    (&raw const region) as c_long,
                )
            },
            0
        );

        let mark_private = KvmMemoryAttributes {
            address: DATA_BASE,
            size: ctx.data_bytes,
            attributes: KVM_MEMORY_ATTRIBUTE_PRIVATE,
            flags: 0,
        };
        // SAFETY: valid vm fd and `KvmMemoryAttributes`.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vm.as_raw_fd() as c_long,
                    KVM_SET_MEMORY_ATTRIBUTES,
                    (&raw const mark_private) as c_long,
                )
            },
            0
        );

        // SAFETY: valid vm fd.
        let vcpu_raw = unsafe {
            syscall(
                SYS_IOCTL,
                vm.as_raw_fd() as c_long,
                KVM_CREATE_VCPU,
                0 as c_long,
            )
        };
        assert!(vcpu_raw >= 0);
        // SAFETY: fresh owned vcpu fd.
        let vcpu = unsafe { OwnedFd::from_raw_fd(vcpu_raw as c_int) };
        // SAFETY: valid vcpu fd and `run_sz`.
        let run_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                *run_sz,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                vcpu.as_raw_fd(),
                0,
            )
        };
        assert_ne!(run_ptr, MAP_FAILED);
        let run = RawMap(run_ptr.cast(), *run_sz);

        // Configure supported CPUID so KVM permits long-mode EFER.LME|LMA.
        // struct kvm_cpuid2: 8-byte header + nent * 40-byte entries.
        let mut cpuid_buf = vec![0u32; 2 + 256 * 10];
        cpuid_buf[0] = 256;
        // SAFETY: `cpuid_buf` holds `kvm_cpuid2` header + 256 entries.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    kvm.as_raw_fd() as c_long,
                    KVM_GET_SUPPORTED_CPUID,
                    cpuid_buf.as_mut_ptr() as c_long,
                )
            },
            0
        );
        // SAFETY: valid vcpu fd and `cpuid_buf` populated by `KVM_GET_SUPPORTED_CPUID`.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vcpu.as_raw_fd() as c_long,
                    KVM_SET_CPUID2,
                    cpuid_buf.as_ptr() as c_long,
                )
            },
            0
        );

        let mut sregs = KvmSregs::default();
        // SAFETY: valid vcpu fd and `KvmSregs` buffer.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vcpu.as_raw_fd() as c_long,
                    KVM_GET_SREGS,
                    (&raw mut sregs) as c_long,
                )
            },
            0
        );
        sregs.cr0 = (1 << 0) | (1 << 1) | (1 << 4) | (1 << 5) | (1 << 16) | (1 << 18) | (1 << 31);
        sregs.cr3 = PML4_GPA;
        sregs.cr4 = 1 << 5;
        sregs.efer = (1 << 8) | (1 << 10);
        sregs.cs = KvmSegment {
            base: 0,
            limit: 0xffff_ffff,
            selector: 0x10,
            type_: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 1,
            g: 1,
            ..KvmSegment::default()
        };
        let data_seg = KvmSegment {
            base: 0,
            limit: 0xffff_ffff,
            selector: 0x18,
            type_: 0x3,
            present: 1,
            dpl: 0,
            db: 1,
            s: 1,
            l: 0,
            g: 1,
            ..KvmSegment::default()
        };
        sregs.ds = data_seg;
        sregs.es = data_seg;
        sregs.ss = data_seg;
        sregs.fs = data_seg;
        sregs.gs = data_seg;
        sregs.tr = KvmSegment {
            base: 0,
            limit: 0xffff,
            selector: 0,
            type_: 0xb,
            present: 1,
            ..KvmSegment::default()
        };
        sregs.gdt = KvmDtable {
            base: GDT_GPA,
            limit: 31,
            padding: [0; 3],
        };
        // SAFETY: valid vcpu fd and `KvmSregs`.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vcpu.as_raw_fd() as c_long,
                    KVM_SET_SREGS,
                    (&raw const sregs) as c_long,
                )
            },
            0
        );
        let regs = KvmRegs {
            rip: CODE_GPA,
            rsp: STACK_TOP,
            rflags: 2,
            ..KvmRegs::default()
        };
        // SAFETY: valid vcpu fd and `KvmRegs`.
        assert_eq!(
            unsafe {
                syscall(
                    SYS_IOCTL,
                    vcpu.as_raw_fd() as c_long,
                    KVM_SET_REGS,
                    (&raw const regs) as c_long,
                )
            },
            0
        );

        // Warm-up to port 0x81.
        // SAFETY: valid vcpu fd.
        assert_eq!(
            unsafe { syscall(SYS_IOCTL, vcpu.as_raw_fd() as c_long, KVM_RUN, 0 as c_long) },
            0
        );
        // SAFETY: reading `kvm_run` PIO exit fields.
        let (reason, port) = unsafe {
            (
                core::ptr::read_volatile(run.0.add(8).cast::<u32>()),
                core::ptr::read_volatile(run.0.add(34).cast::<u16>()),
            )
        };
        assert_eq!((reason, port), (KVM_EXIT_IO, 0x81));

        let mut faults = 0u64;
        let start = Instant::now();
        loop {
            // SAFETY: valid vcpu fd.
            let rc =
                unsafe { syscall(SYS_IOCTL, vcpu.as_raw_fd() as c_long, KVM_RUN, 0 as c_long) };
            // SAFETY: reading `kvm_run.exit_reason`.
            let exit_reason = unsafe { core::ptr::read_volatile(run.0.add(8).cast::<u32>()) };
            if rc == -1 && exit_reason == KVM_EXIT_MEMORY_FAULT {
                // SAFETY: reading `kvm_run.memory_fault.gpa`.
                let gpa = unsafe { core::ptr::read_volatile(run.0.add(40).cast::<u64>()) };
                let page_gpa = gpa & !(PAGE_SIZE - 1);
                let rel = (page_gpa - DATA_BASE) as usize;
                // SAFETY: `page_gpa..page_gpa+PAGE` is inside `ram` and `rel..rel+PAGE` is inside `source_buf`.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ctx.source_buf.as_ptr().add(rel),
                        ram.0.add(page_gpa as usize),
                        PAGE,
                    );
                }
                let clear = KvmMemoryAttributes {
                    address: page_gpa,
                    size: PAGE_SIZE,
                    attributes: 0,
                    flags: 0,
                };
                // SAFETY: valid vm fd and `KvmMemoryAttributes`.
                assert_eq!(
                    unsafe {
                        syscall(
                            SYS_IOCTL,
                            vm.as_raw_fd() as c_long,
                            KVM_SET_MEMORY_ATTRIBUTES,
                            (&raw const clear) as c_long,
                        )
                    },
                    0
                );
                faults += 1;
                continue;
            }
            assert_eq!(
                rc, 0,
                "unexpected KVM_RUN failure exit_reason={exit_reason}"
            );
            assert_eq!(exit_reason, KVM_EXIT_IO);
            // SAFETY: reading `kvm_run` PIO exit fields.
            let (out_port, data_off) = unsafe {
                (
                    core::ptr::read_volatile(run.0.add(34).cast::<u16>()),
                    core::ptr::read_volatile(run.0.add(40).cast::<u64>()) as usize,
                )
            };
            assert_eq!(out_port, 0x80);
            // SAFETY: `data_off` is within `run` page.
            let got = unsafe { core::ptr::read_volatile(run.0.add(data_off)) };
            assert_eq!(got, ctx.expected_sum);
            break;
        }
        let elapsed = start.elapsed();

        Some(Sample {
            ns_per_page: elapsed.as_nanos() as f64 / ctx.pages as f64,
            faults,
            maps_lines: None,
            file_pmd_kb: file_pmd_mapped_kb(),
        })
    }

    fn run_monitor_arm(ctx: &BenchCtx, arm: Arm) -> Sample {
        let ram = Arc::new(GuestRam::reserve(ctx.total_ram).expect("reserve"));
        let faults = Arc::new(AtomicU64::new(0));
        let watch = match arm {
            Arm::MonitorBaseline => {
                ram.map_piece(DATA_BASE, ctx.backing_file.as_fd(), 0, ctx.data_bytes)
                    .expect("baseline map_piece");
                None
            }
            Arm::MonitorUffdFill4k => {
                let ram_cb = Arc::clone(&ram);
                let src_cb = Arc::clone(&ctx.source_buf);
                let faults_cb = Arc::clone(&faults);
                Some(
                    ram.watch_missing(&[(DATA_BASE, ctx.data_bytes)], move |off, len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = (off - DATA_BASE) as usize;
                        ram_cb.fill(off, &src_cb[rel..rel + len as usize])
                    })
                    .expect("watch_missing fill"),
                )
            }
            Arm::MonitorUffdMap4k => {
                let ram_cb = Arc::clone(&ram);
                let file_cb = Arc::clone(&ctx.backing_file);
                let faults_cb = Arc::clone(&faults);
                Some(
                    ram.watch_missing(&[(DATA_BASE, ctx.data_bytes)], move |off, len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = off - DATA_BASE;
                        ram_cb.map_piece(off, file_cb.as_fd(), rel, len)
                    })
                    .expect("watch_missing map 4k"),
                )
            }
            Arm::MonitorUffdMap256k => {
                let ram_cb = Arc::clone(&ram);
                let file_cb = Arc::clone(&ctx.backing_file);
                let faults_cb = Arc::clone(&faults);
                let data_bytes = ctx.data_bytes;
                Some(
                    ram.watch_missing(&[(DATA_BASE, data_bytes)], move |off, _len| {
                        faults_cb.fetch_add(1, Ordering::Relaxed);
                        let rel = (off - DATA_BASE) & !(UNIT_256K - 1);
                        let unit_len = UNIT_256K.min(data_bytes - rel);
                        ram_cb.map_piece(DATA_BASE + rel, file_cb.as_fd(), rel, unit_len)
                    })
                    .expect("watch_missing map 256k"),
                )
            }
            _ => unreachable!(),
        };

        let mut byte = [0u8; 1];
        let mut sum = 0u8;
        let start = Instant::now();
        for i in 0..ctx.pages {
            ram.read(DATA_BASE + (i as u64) * PAGE_SIZE, &mut byte)
                .expect("monitor read");
            sum = sum.wrapping_add(byte[0]);
        }
        let elapsed = start.elapsed();
        assert_eq!(sum, ctx.expected_sum);

        let maps_lines = if arm.records_maps() {
            Some(count_maps_lines())
        } else {
            None
        };
        let file_pmd_kb = file_pmd_mapped_kb();

        if let Some(w) = watch {
            w.stop().expect("watch stop");
        }
        drop(ram);

        Sample {
            ns_per_page: elapsed.as_nanos() as f64 / ctx.pages as f64,
            faults: faults.load(Ordering::Relaxed),
            maps_lines,
            file_pmd_kb,
        }
    }

    fn median(sorted: &[f64]) -> f64 {
        let n = sorted.len();
        if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        }
    }

    pub fn run() {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping ram_missing benchmark: /dev/kvm unavailable");
                return;
            }
            Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
        };

        // Probe kernel-mode userfaultfd availability before allocating data.
        let probe_ram = GuestRam::reserve(PAGE_SIZE).expect("probe reserve");
        match probe_ram.watch_missing(&[(0, PAGE_SIZE)], |_, _| Ok(())) {
            Ok(w) => w.stop().expect("probe watch stop"),
            Err(PlatformError::Unsupported) => {
                eprintln!(
                    "skipping ram_missing benchmark: kernel-mode userfaultfd unavailable on this host"
                );
                return;
            }
            Err(e) => panic!("unexpected watch_missing probe error: {e:?}"),
        }
        drop(probe_ram);

        let pages = std::env::var("RAM_MISSING_PAGES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0 && n % 64 == 0)
            .unwrap_or(DEFAULT_PAGES);
        let rounds = std::env::var("RAM_MISSING_ROUNDS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n >= 10)
            .unwrap_or(DEFAULT_ROUNDS);

        let data_bytes = (pages as u64) * PAGE_SIZE;
        let total_ram = DATA_BASE + data_bytes;

        let mut source = vec![0u8; data_bytes as usize];
        let mut expected_sum = 0u8;
        for i in 0..pages {
            let val = ((i.wrapping_mul(31).wrapping_add(7)) & 0xff) as u8;
            source[i * PAGE] = val;
            expected_sum = expected_sum.wrapping_add(val);
        }

        let tmp = TempDir::new("ram-missing-bench");
        let backing_path = tmp.path().join("backing.bin");
        fs::write(&backing_path, &source).expect("write backing file");
        let mut backing_file = File::open(&backing_path).expect("open backing file");
        // Populate the kernel page cache for the backing file once up front.
        let mut sink = vec![0u8; data_bytes as usize];
        backing_file.read_exact(&mut sink).expect("warm page cache");
        drop(sink);

        let (raw_kvm, sw_vm_skip_reason) = match probe_sw_protected_vm() {
            Ok(pair) => (Some(pair), None),
            Err(reason) => (None, Some(reason)),
        };

        let ctx = BenchCtx {
            kvm,
            raw_kvm,
            sw_vm_skip_reason,
            pages,
            data_bytes,
            total_ram,
            expected_sum,
            guest_code: build_guest_code(pages as u32),
            source_buf: Arc::new(source),
            backing_file: Arc::new(backing_file),
            _tmp: tmp,
        };

        println!("=== Missing GuestRam first-touch latency (4 KiB pages) ===");
        println!("pages={pages}, rounds={rounds}, unit_256k={UNIT_256K}");
        println!("load average at start: {}", read_loadavg());

        // One unmeasured warm-up pass across all arms.
        for &arm in &Arm::ALL {
            match arm {
                Arm::GuestBaseline
                | Arm::GuestUffdFill4k
                | Arm::GuestUffdMap4k
                | Arm::GuestUffdMap256k
                | Arm::GuestKvmExit4k => {
                    let _ = run_guest_arm(&ctx, arm);
                }
                Arm::MonitorBaseline
                | Arm::MonitorUffdFill4k
                | Arm::MonitorUffdMap4k
                | Arm::MonitorUffdMap256k => {
                    let _ = run_monitor_arm(&ctx, arm);
                }
            }
        }

        let mut times: [Vec<f64>; 9] = core::array::from_fn(|_| Vec::with_capacity(rounds));
        let mut faults: [u64; 9] = [0; 9];
        let mut maps_end: [Option<usize>; 9] = [None; 9];
        let mut file_pmd_kb: [u64; 9] = [0; 9];

        for round in 0..rounds {
            let mut order = Arm::ALL;
            if round % 2 == 1 {
                order.reverse();
            }
            for arm in order {
                let sample = match arm {
                    Arm::GuestBaseline
                    | Arm::GuestUffdFill4k
                    | Arm::GuestUffdMap4k
                    | Arm::GuestUffdMap256k
                    | Arm::GuestKvmExit4k => run_guest_arm(&ctx, arm),
                    Arm::MonitorBaseline
                    | Arm::MonitorUffdFill4k
                    | Arm::MonitorUffdMap4k
                    | Arm::MonitorUffdMap256k => Some(run_monitor_arm(&ctx, arm)),
                };
                if let Some(s) = sample {
                    let idx = arm.idx();
                    times[idx].push(s.ns_per_page);
                    faults[idx] = s.faults;
                    maps_end[idx] = s.maps_lines;
                    file_pmd_kb[idx] = s.file_pmd_kb;
                }
            }
        }

        println!(
            "{:<7} | {:<20} | {:>12} | {:>12} | {:>12} | {:>7} | {:>10} | {:>11}",
            "actor",
            "arm",
            "med ns/pg",
            "min ns/pg",
            "max ns/pg",
            "faults",
            "maps_lines",
            "file_pmd_kB"
        );
        for arm in Arm::ALL {
            let idx = arm.idx();
            if times[idx].is_empty() {
                let reason = ctx.sw_vm_skip_reason.as_deref().unwrap_or("unavailable");
                println!(
                    "{:<7} | {:<20} | {:>12} | {:>12} | {:>12} | {:>7} | - ({reason})",
                    arm.actor(),
                    arm.name(),
                    "-",
                    "-",
                    "-",
                    "-"
                );
                continue;
            }
            let mut sorted = times[idx].clone();
            sorted.sort_by(f64::total_cmp);
            let med = median(&sorted);
            let min = sorted[0];
            let max = sorted[sorted.len() - 1];
            let maps_col = match maps_end[idx] {
                Some(n) => format!("{n}"),
                None => "-".to_string(),
            };
            println!(
                "{:<7} | {:<20} | {:>12.1} | {:>12.1} | {:>12.1} | {:>7} | {:>10} | {:>11}",
                arm.actor(),
                arm.name(),
                med,
                min,
                max,
                faults[idx],
                maps_col,
                file_pmd_kb[idx]
            );
        }
        println!(
            "{:<7} | {:<20} | {:>12} | {:>12} | {:>12} | {:>7} | - (KVM exit covers guest accesses only)",
            "monitor", "kvm_exit_4k", "-", "-", "-", "-"
        );
        println!("load average at end: {}", read_loadavg());
    }
}
