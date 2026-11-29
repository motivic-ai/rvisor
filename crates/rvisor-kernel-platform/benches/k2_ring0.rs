//! Package K2 comparison benchmark:
//!   `native Linux` | `runsc` (`--platform=kvm`, `--platform=systrap`) |
//!   `rvisor K1 (KvmPlatform, host warden)` |
//!   `rvisor K2(a) (hosted Rust in KVM guest Ring 0, bluepill host exits)` |
//!   `rvisor K2(b) (freestanding Ring-0 kernel + shared-memory Host I/O Ring)`
//!
//! Runs the exact same freestanding 6-syscall ELF64 guest binary
//! (`benches/guests/scoreboard_guest.c`) in one run on the same host across:
//! 1. `syscall`   (20,000 × `getpid`: pure userspace-kernel syscall)
//! 2. `pagefault` (1,024 × 4 KiB anonymous demand `#PF`)
//! 3. `writeio`   (20,000 × 16-byte `write(2, ...)` to `/dev/null`: host-crossing I/O)
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench k2_ring0`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("k2_ring0 benchmark requires Linux x86_64 with /dev/kvm");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_k2::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_k2 {
    use core::arch::{asm, naked_asm};
    use core::ffi::{c_char, c_int, c_long, c_void};
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::fs::{self, File, OpenOptions};
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, USER_CS, USER_DS, USER32_CS, X86_64, eflags};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, PlatformError,
        Prot, SpaceId, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{KvmPlatform, LinuxHost};

    // -----------------------------------------------------------------------
    // Constants & Linux / KVM UAPI
    // -----------------------------------------------------------------------

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;

    const SYS_WRITE: u64 = 1;
    const SYS_MMAP: u64 = 9;
    const SYS_MUNMAP: u64 = 11;
    const SYS_GETPID: u64 = 39;
    const SYS_CLOCK_GETTIME: u64 = 228;
    const SYS_EXIT_GROUP: u64 = 231;

    const PT_LOAD: u32 = 1;
    const PF_X: u32 = 1;
    const PF_W: u32 = 2;
    const PF_R: u32 = 4;

    const SYSCALL_ITERS: u64 = 20_000;
    const PAGEFAULT_PAGES: u64 = 1_024;
    const WRITEIO_ITERS: u64 = 20_000;
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(30);
    const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(500);

    const SYS_IOCTL: c_long = 16;
    const O_RDWR: c_int = 2;
    const O_CLOEXEC: c_int = 0x80000;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const MAP_SHARED: c_int = 0x01;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    const KVM_CREATE_VM: c_long = 0xae01;
    const KVM_GET_VCPU_MMAP_SIZE: c_long = 0xae04;
    const KVM_GET_SUPPORTED_CPUID: c_long = 0xc008_ae05;
    const KVM_CREATE_VCPU: c_long = 0xae41;
    const KVM_SET_USER_MEMORY_REGION: c_long = 0x4020_ae46;
    const KVM_SET_TSS_ADDR: c_long = 0xae47;
    const KVM_SET_IDENTITY_MAP_ADDR: c_long = 0x4008_ae48;
    const KVM_RUN: c_long = 0xae80;
    const KVM_SET_REGS: c_long = 0x4090_ae82;
    const KVM_GET_SREGS: c_long = 0x8138_ae83;
    const KVM_SET_SREGS: c_long = 0x4138_ae84;
    const KVM_SET_MSRS: c_long = 0x4008_ae89;
    const KVM_SET_CPUID2: c_long = 0x4008_ae90;
    const KVM_GET_TSC_KHZ: c_long = 0xaea3;

    const KVM_MEM_READONLY: u32 = 1 << 1;

    const KVM_EXIT_IO: u32 = 2;
    const KVM_EXIT_INTR: u32 = 10;

    const KVM_RUN_OFF_EXIT_REASON: usize = 8;
    const KVM_RUN_OFF_IO_PORT: usize = 34;

    const KVM_IDENTITY_MAP_GPA: u64 = 0xfffb_c000;
    const KVM_TSS_GPA: u64 = 0xfffb_d000;

    const KERNEL_CS_SEL: u16 = 0x08;
    const TSS_SEL: u16 = 0x38;

    const MSR_STAR: u32 = 0xc000_0081;
    const MSR_LSTAR: u32 = 0xc000_0082;
    const MSR_CSTAR: u32 = 0xc000_0083;
    const MSR_SFMASK: u32 = 0xc000_0084;
    const MSR_GS_BASE: u32 = 0xc000_0101;
    const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;

    const GUEST_MSR_STAR: u64 = (USER32_CS << 48) | ((KERNEL_CS_SEL as u64) << 32);
    const GUEST_MSR_SFMASK: u64 =
        eflags::IF | eflags::DF | eflags::TF | eflags::NT | eflags::RF | eflags::AC | eflags::IOPL;

    const CR0_PE: u64 = 1 << 0;
    const CR0_MP: u64 = 1 << 1;
    const CR0_ET: u64 = 1 << 4;
    const CR0_NE: u64 = 1 << 5;
    const CR0_WP: u64 = 1 << 16;
    const CR0_AM: u64 = 1 << 18;
    const CR0_PG: u64 = 1 << 31;
    const GUEST_CR0: u64 = CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_AM | CR0_PG;

    const CR4_PAE: u64 = 1 << 5;
    const CR4_OSFXSR: u64 = 1 << 9;
    const CR4_OSXMMEXCPT: u64 = 1 << 10;
    const GUEST_CR4: u64 = CR4_PAE | CR4_OSFXSR | CR4_OSXMMEXCPT;

    const EFER_SCE: u64 = 1 << 0;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;
    const EFER_NXE: u64 = 1 << 11;
    const GUEST_EFER: u64 = EFER_SCE | EFER_LME | EFER_LMA | EFER_NXE;

    const PTE_PRESENT: u64 = 1 << 0;
    const PTE_WRITABLE: u64 = 1 << 1;
    const PTE_USER: u64 = 1 << 2;
    const PTE_ACCESSED: u64 = 1 << 5;
    const PTE_DIRTY: u64 = 1 << 6;
    const PDE_PS: u64 = 1 << 7;
    const PTE_NX: u64 = 1 << 63;
    const PTE_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
    const CANONICAL_USER_MAX: u64 = 0x0000_8000_0000_0000;

    /// Low canonical user stack top for K2(a)/K2(b) guests (`< 2 GiB`, guaranteed
    /// disjoint from host PIE `.text` at `~0x55xx..` and host `mmap` at `~0x7fxx..`).
    const K2_GUEST_STACK_TOP: u64 = 0x0000_0000_7000_0000;
    const K2_GUEST_STACK_PAGES: u64 = 16; // 64 KiB
    const K2_GUEST_MMAP_BASE: u64 = 0x0000_0000_1000_0000;

    const PORT_HOST_CALL: u16 = 0x81;
    const PORT_EXIT: u16 = 0x82;
    const PORT_ERR: u16 = 0x83;

    const MAX_VMAS: usize = 32;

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

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmMsrEntry {
        index: u32,
        reserved: u32,
        data: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct KvmMsrs<const N: usize> {
        nmsrs: u32,
        pad: u32,
        entries: [KvmMsrEntry; N],
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct KvmCpuidEntry2 {
        function: u32,
        index: u32,
        flags: u32,
        eax: u32,
        ebx: u32,
        ecx: u32,
        edx: u32,
        padding: [u32; 3],
    }

    #[repr(C)]
    struct KvmCpuid2<const N: usize> {
        nent: u32,
        padding: u32,
        entries: [KvmCpuidEntry2; N],
    }

    unsafe extern "C" {
        fn syscall(num: c_long, ...) -> c_long;
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
    }

    #[inline]
    fn ioctl_val(fd: c_int, req: c_long, arg: u64) -> Result<c_int, String> {
        // SAFETY: Valid Linux ioctl ABI.
        let rc = unsafe { syscall(SYS_IOCTL, fd as c_long, req, arg as c_long) };
        if rc < 0 {
            return Err(format!(
                "ioctl(0x{req:x}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(rc as c_int)
    }

    #[inline]
    fn ioctl_ptr<T>(fd: c_int, req: c_long, ptr: *mut T) -> Result<c_int, String> {
        ioctl_val(fd, req, ptr as usize as u64)
    }

    struct MmapRegion {
        ptr: *mut u8,
        len: usize,
    }

    impl MmapRegion {
        fn alloc_anon(len: usize) -> Result<Self, String> {
            // SAFETY: Anonymous private RW mapping of `len` bytes.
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
            if ptr == MAP_FAILED {
                return Err(format!(
                    "mmap({len}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self {
                ptr: ptr.cast::<u8>(),
                len,
            })
        }

        fn map_shared_fd(fd: c_int, len: usize) -> Result<Self, String> {
            // SAFETY: Mapping KVM vcpu `kvm_run` shared page.
            let ptr = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    0,
                )
            };
            if ptr == MAP_FAILED {
                return Err(format!(
                    "mmap(kvm_run, {len}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self {
                ptr: ptr.cast::<u8>(),
                len,
            })
        }

        fn base_usize(&self) -> usize {
            self.ptr as usize
        }
    }

    impl Drop for MmapRegion {
        fn drop(&mut self) {
            // SAFETY: Valid mapping owned exclusively by `self`.
            unsafe {
                let _ = munmap(self.ptr.cast::<c_void>(), self.len);
            }
        }
    }

    // -----------------------------------------------------------------------
    // TempDir + bounded subprocess helpers (matching runsc_scoreboard.rs)
    // -----------------------------------------------------------------------

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-k2-{tag}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create isolated temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn spawn_pipe_reader<R: Read + Send + 'static>(mut reader: R) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = reader.read_to_string(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    }

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn wait_with_timeout(
            mut self,
            timeout: Duration,
            stderr_is_piped: bool,
        ) -> Result<(i32, String, String), String> {
            let child = self.0.as_mut().expect("child present");
            let out_rx = child.stdout.take().map(spawn_pipe_reader);
            let err_rx = if stderr_is_piped {
                child.stderr.take().map(spawn_pipe_reader)
            } else {
                None
            };
            let collect = |rx: Option<mpsc::Receiver<String>>| -> String {
                rx.and_then(|r| r.recv_timeout(PIPE_DRAIN_GRACE).ok())
                    .unwrap_or_default()
            };
            let start = Instant::now();
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break st,
                    Ok(None) => {
                        if start.elapsed() >= timeout {
                            let _ = child.kill();
                            let _ = child.wait();
                            self.0 = None;
                            return Err(format!("timed out after {}s", timeout.as_secs()));
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        self.0 = None;
                        return Err(format!("try_wait error: {e}"));
                    }
                }
            };
            self.0 = None;
            Ok((
                status.code().unwrap_or(-1),
                collect(out_rx),
                collect(err_rx),
            ))
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn run_cmd_bounded(cmd: &mut Command, discard_stderr: bool) -> Result<String, String> {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        if discard_stderr {
            cmd.stderr(Stdio::null());
        } else {
            cmd.stderr(Stdio::piped());
        }
        let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        let (code, stdout, stderr) =
            ChildGuard(Some(child)).wait_with_timeout(SUBPROCESS_TIMEOUT, !discard_stderr)?;
        if code != 0 {
            let detail = stderr.trim();
            return Err(format!(
                "exit status {code}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            ));
        }
        Ok(stdout)
    }

    fn compile_scoreboard_guest(dir: &Path) -> PathBuf {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("benches")
            .join("guests")
            .join("scoreboard_guest.c");
        let bin = dir.join("scoreboard_guest");
        run_cmd_bounded(
            Command::new("cc").args([
                "-O2",
                "-static",
                "-nostdlib",
                "-no-pie",
                "-fno-stack-protector",
                "-fno-builtin",
                "-o",
                bin.to_str().unwrap(),
                src.to_str().unwrap(),
            ]),
            false,
        )
        .expect("compile freestanding scoreboard_guest.c");
        bin
    }

    fn compile_k2b_kernel(dir: &Path) -> Vec<u8> {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("benches")
            .join("guests")
            .join("k2b_kernel.c");
        let ld = dir.join("k2b.ld");
        fs::write(
            &ld,
            "ENTRY(_k2b_boot)\n\
             SECTIONS {\n\
               . = 0xffffffff80200000;\n\
               .text : { *(.text.boot) *(.text*) *(.rodata*) }\n\
               .data : { *(.data*) }\n\
               .bss  : { *(.bss*) *(COMMON) }\n\
               /DISCARD/ : { *(.comment) *(.eh_frame*) *(.note*) }\n\
             }\n",
        )
        .expect("write k2b linker script");
        let out = dir.join("k2b_kernel.bin");
        let wl_t = format!("-Wl,-T,{}", ld.display());
        run_cmd_bounded(
            Command::new("cc").args([
                "-O2",
                "-ffreestanding",
                "-nostdlib",
                "-fno-builtin",
                "-fno-stack-protector",
                "-mno-red-zone",
                "-mno-sse",
                "-mno-sse2",
                "-fno-pic",
                "-fno-pie",
                "-mcmodel=kernel",
                &wl_t,
                "-Wl,--oformat=binary",
                "-o",
                out.to_str().unwrap(),
                src.to_str().unwrap(),
            ]),
            false,
        )
        .expect("compile freestanding k2b_kernel.c");
        fs::read(&out).expect("read k2b_kernel.bin")
    }

    fn detect_runsc() -> Option<(PathBuf, String)> {
        for cand in [
            PathBuf::from("/usr/local/bin/runsc"),
            PathBuf::from("runsc"),
        ] {
            if let Ok(ver) = run_cmd_bounded(Command::new(&cand).arg("--version"), false) {
                let single_line = ver
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Some((cand, single_line));
            }
        }
        None
    }

    fn parse_kv_f64(output: &str, key: &str) -> Result<f64, String> {
        let prefix = format!("{key}=");
        for tok in output.split_whitespace() {
            if let Some(rest) = tok.strip_prefix(&prefix) {
                return rest
                    .parse::<f64>()
                    .map_err(|e| format!("bad float for {key}: {e}"));
            }
        }
        Err(format!("missing `{key}=` in output: {output:?}"))
    }

    fn open_dev_null() -> File {
        OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .expect("open /dev/null")
    }

    // -----------------------------------------------------------------------
    // Shared x86-64 KVM setup helpers (GDT/TSS/IDT/sregs/TSC/ELF64 loader)
    // -----------------------------------------------------------------------

    #[inline]
    fn write_u16_le(base: usize, off: usize, val: u16) {
        // SAFETY: Caller guarantees bounds inside owned arena.
        unsafe {
            core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 2);
        }
    }

    #[inline]
    fn write_u32_le(base: usize, off: usize, val: u32) {
        // SAFETY: Caller guarantees bounds inside owned arena.
        unsafe {
            core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 4);
        }
    }

    #[inline]
    fn write_u64_le(base: usize, off: usize, val: u64) {
        // SAFETY: Caller guarantees bounds inside owned arena.
        unsafe {
            core::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), (base + off) as *mut u8, 8);
        }
    }

    #[inline]
    fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap())
    }

    #[inline]
    fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    }

    #[inline]
    fn read_u64_le(bytes: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    }

    fn init_gdt_and_tss(gdt_host: usize, tss_host: usize, tss_va: u64, rsp0_va: u64) {
        let tss_limit: u32 = 103;
        let tss_desc_lo: u64 = (tss_limit as u64 & 0xffff)
            | ((tss_va & 0x00ff_ffff) << 16)
            | (0x8bu64 << 40)
            | (((tss_va >> 24) & 0xff) << 56);
        let tss_desc_hi: u64 = tss_va >> 32;

        let gdt: [u64; 9] = [
            0x0000_0000_0000_0000, // 0x00: null
            0x00af_9b00_0000_ffff, // 0x08: KERNEL_CS (64-bit Ring 0)
            0x00cf_9300_0000_ffff, // 0x10: KERNEL_DS (Ring 0)
            0x0000_0000_0000_0000, // 0x18: unused
            0x00cf_fb00_0000_ffff, // 0x23: USER32_CS (for STAR)
            0x00cf_f300_0000_ffff, // 0x2b: USER_DS (Ring 3)
            0x00af_fb00_0000_ffff, // 0x33: USER_CS (64-bit Ring 3)
            tss_desc_lo,           // 0x38: TSS low
            tss_desc_hi,           // 0x40: TSS high
        ];
        for (i, &desc) in gdt.iter().enumerate() {
            write_u64_le(gdt_host, i * 8, desc);
        }
        write_u64_le(tss_host, 4, rsp0_va);
        write_u16_le(tss_host, 102, 104);
    }

    fn init_idt_entries(idt_host: usize, pf_handler_va: u64, default_exc_va: u64) {
        for vec in 0..32usize {
            let va = if vec == 14 {
                pf_handler_va
            } else {
                default_exc_va
            };
            let gate_off = vec * 16;
            write_u16_le(idt_host, gate_off, va as u16);
            write_u16_le(idt_host, gate_off + 2, KERNEL_CS_SEL);
            // SAFETY: Within 4 KiB IDT page.
            unsafe {
                *((idt_host + gate_off + 4) as *mut u8) = 0; // IST = 0
                *((idt_host + gate_off + 5) as *mut u8) = 0x8e; // P=1, DPL=0, 64-bit interrupt gate
            }
            write_u16_le(idt_host, gate_off + 6, (va >> 16) as u16);
            write_u32_le(idt_host, gate_off + 8, (va >> 32) as u32);
            write_u32_le(idt_host, gate_off + 12, 0);
        }
    }

    const fn user_cs_seg() -> KvmSegment {
        KvmSegment {
            base: 0,
            limit: 0xffff_ffff,
            selector: USER_CS as u16,
            typ: 0xb,
            present: 1,
            dpl: 3,
            db: 0,
            s: 1,
            l: 1,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    const fn user_ds_seg() -> KvmSegment {
        KvmSegment {
            base: 0,
            limit: 0xffff_ffff,
            selector: USER_DS as u16,
            typ: 0x3,
            present: 1,
            dpl: 3,
            db: 1,
            s: 1,
            l: 0,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    const fn tss_seg(tss_va: u64) -> KvmSegment {
        KvmSegment {
            base: tss_va,
            limit: 103,
            selector: TSS_SEL,
            typ: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 0,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    const fn unusable_seg() -> KvmSegment {
        KvmSegment {
            base: 0,
            limit: 0,
            selector: 0,
            typ: 0,
            present: 0,
            dpl: 0,
            db: 0,
            s: 0,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 1,
            padding: 0,
        }
    }

    #[inline]
    fn host_rdtsc() -> u64 {
        let lo: u32;
        let hi: u32;
        // SAFETY: `rdtsc` is always available on x86-64.
        unsafe {
            asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
        }
        ((hi as u64) << 32) | (lo as u64)
    }

    fn open_kvm_vm_and_vcpu() -> Result<(OwnedFd, OwnedFd, OwnedFd, MmapRegion, u64), String> {
        let dev = b"/dev/kvm\0";
        // SAFETY: Valid NUL-terminated path.
        let kvm_raw = unsafe { open(dev.as_ptr().cast::<c_char>(), O_RDWR | O_CLOEXEC) };
        if kvm_raw < 0 {
            return Err(format!(
                "/dev/kvm unavailable: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: Fresh fd from `open`.
        let kvm_fd = unsafe { OwnedFd::from_raw_fd(kvm_raw) };
        let vm_raw = ioctl_val(kvm_fd.as_raw_fd(), KVM_CREATE_VM, 0)?;
        // SAFETY: Fresh fd from `KVM_CREATE_VM`.
        let vm_fd = unsafe { OwnedFd::from_raw_fd(vm_raw) };

        let _ = ioctl_val(vm_fd.as_raw_fd(), KVM_SET_TSS_ADDR, KVM_TSS_GPA);
        let mut id_addr = KVM_IDENTITY_MAP_GPA;
        let _ = ioctl_ptr(vm_fd.as_raw_fd(), KVM_SET_IDENTITY_MAP_ADDR, &mut id_addr);

        let vcpu_raw = ioctl_val(vm_fd.as_raw_fd(), KVM_CREATE_VCPU, 0)?;
        // SAFETY: Fresh fd from `KVM_CREATE_VCPU`.
        let vcpu_fd = unsafe { OwnedFd::from_raw_fd(vcpu_raw) };

        // Populate guest CPUID before `KVM_SET_SREGS` so Long Mode / NX / SYSCALL / FXSR are enabled.
        let mut cpuid = Box::new(KvmCpuid2 {
            nent: 256,
            padding: 0,
            entries: [KvmCpuidEntry2::default(); 256],
        });
        ioctl_ptr(
            kvm_fd.as_raw_fd(),
            KVM_GET_SUPPORTED_CPUID,
            &mut *cpuid as *mut KvmCpuid2<256>,
        )?;
        ioctl_ptr(
            vcpu_fd.as_raw_fd(),
            KVM_SET_CPUID2,
            &mut *cpuid as *mut KvmCpuid2<256>,
        )?;

        let mmap_sz = ioctl_val(kvm_fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)? as usize;
        let run_map = MmapRegion::map_shared_fd(vcpu_fd.as_raw_fd(), mmap_sz)?;

        let tsc_khz = ioctl_val(vcpu_fd.as_raw_fd(), KVM_GET_TSC_KHZ, 0)
            .map(|k| k as u64)
            .unwrap_or_else(|_| {
                let t0 = Instant::now();
                let c0 = host_rdtsc();
                std::thread::sleep(Duration::from_millis(10));
                let c1 = host_rdtsc();
                let ns = t0.elapsed().as_nanos() as u64;
                ((c1.saturating_sub(c0) as u128 * 1_000_000u128) / (ns.max(1) as u128)) as u64
            });
        let tsc_hz = tsc_khz.max(1) * 1000;
        let tsc_mult = ((1_000_000_000u128 << 32) / (tsc_hz as u128)) as u64;
        Ok((kvm_fd, vm_fd, vcpu_fd, run_map, tsc_mult))
    }

    fn register_memslot(
        vm_fd: c_int,
        slot: u32,
        gpa: u64,
        size: u64,
        userspace_addr: u64,
        flags: u32,
    ) -> Result<(), String> {
        let mut reg = KvmUserspaceMemoryRegion {
            slot,
            flags,
            guest_phys_addr: gpa,
            memory_size: size,
            userspace_addr,
        };
        ioctl_ptr(vm_fd, KVM_SET_USER_MEMORY_REGION, &mut reg)?;
        Ok(())
    }

    /// Host-side 4-level page-table builder operating over a contiguous arena at `arena_base`.
    struct PtBuilder {
        arena_host: usize,
        arena_gpa_base: u64,
        pml4_gpa: u64,
        next_pt_gpa: u64,
        limit_pt_gpa: u64,
    }

    impl PtBuilder {
        fn new(
            arena_host: usize,
            arena_gpa_base: u64,
            pt_start_gpa: u64,
            pt_limit_gpa: u64,
        ) -> Self {
            let mut b = Self {
                arena_host,
                arena_gpa_base,
                pml4_gpa: 0,
                next_pt_gpa: pt_start_gpa,
                limit_pt_gpa: pt_limit_gpa,
            };
            b.pml4_gpa = b.alloc_page();
            b
        }

        fn gpa_to_ptr(&self, gpa: u64) -> *mut u64 {
            let off = (gpa - self.arena_gpa_base) as usize;
            (self.arena_host + off) as *mut u64
        }

        fn alloc_page(&mut self) -> u64 {
            assert!(
                self.next_pt_gpa + PAGE_U64 <= self.limit_pt_gpa,
                "PT arena exhausted"
            );
            let gpa = self.next_pt_gpa;
            self.next_pt_gpa += PAGE_U64;
            // SAFETY: Zero 4 KiB inside owned arena.
            unsafe {
                core::ptr::write_bytes(self.gpa_to_ptr(gpa).cast::<u8>(), 0, PAGE);
            }
            gpa
        }

        fn map_4k(&mut self, va: u64, gpa: u64, leaf_flags: u64, user_branch: bool) {
            let branch_flags = PTE_PRESENT | PTE_WRITABLE | if user_branch { PTE_USER } else { 0 };
            let pml4_i = ((va >> 39) & 0x1ff) as usize;
            let pdpt_i = ((va >> 30) & 0x1ff) as usize;
            let pd_i = ((va >> 21) & 0x1ff) as usize;
            let pt_i = ((va >> 12) & 0x1ff) as usize;

            // SAFETY: Valid 512-entry page tables in owned arena.
            unsafe {
                let pml4 = self.gpa_to_ptr(self.pml4_gpa);
                if (*pml4.add(pml4_i) & PTE_PRESENT) == 0 {
                    let ng = self.alloc_page();
                    *pml4.add(pml4_i) = ng | branch_flags;
                } else if user_branch {
                    *pml4.add(pml4_i) |= PTE_USER;
                }
                let pdpt = self.gpa_to_ptr(*pml4.add(pml4_i) & PTE_ADDR_MASK);
                if (*pdpt.add(pdpt_i) & PTE_PRESENT) == 0 {
                    let ng = self.alloc_page();
                    *pdpt.add(pdpt_i) = ng | branch_flags;
                } else if user_branch {
                    *pdpt.add(pdpt_i) |= PTE_USER;
                }
                let pd = self.gpa_to_ptr(*pdpt.add(pdpt_i) & PTE_ADDR_MASK);
                if (*pd.add(pd_i) & PTE_PRESENT) == 0 {
                    let ng = self.alloc_page();
                    *pd.add(pd_i) = ng | branch_flags;
                } else if user_branch {
                    *pd.add(pd_i) |= PTE_USER;
                }
                let pt = self.gpa_to_ptr(*pd.add(pd_i) & PTE_ADDR_MASK);
                *pt.add(pt_i) = (gpa & PTE_ADDR_MASK) | leaf_flags;
            }
        }

        fn map_2m_supervisor(&mut self, va: u64, gpa: u64, leaf_flags: u64) {
            assert_eq!(va & ((2 << 20) - 1), 0);
            assert_eq!(gpa & ((2 << 20) - 1), 0);
            let branch_flags = PTE_PRESENT | PTE_WRITABLE;
            let pml4_i = ((va >> 39) & 0x1ff) as usize;
            let pdpt_i = ((va >> 30) & 0x1ff) as usize;
            let pd_i = ((va >> 21) & 0x1ff) as usize;

            // SAFETY: Valid 512-entry page tables in owned arena.
            unsafe {
                let pml4 = self.gpa_to_ptr(self.pml4_gpa);
                if (*pml4.add(pml4_i) & PTE_PRESENT) == 0 {
                    let ng = self.alloc_page();
                    *pml4.add(pml4_i) = ng | branch_flags;
                }
                let pdpt = self.gpa_to_ptr(*pml4.add(pml4_i) & PTE_ADDR_MASK);
                if (*pdpt.add(pdpt_i) & PTE_PRESENT) == 0 {
                    let ng = self.alloc_page();
                    *pdpt.add(pdpt_i) = ng | branch_flags;
                }
                let pd = self.gpa_to_ptr(*pdpt.add(pdpt_i) & PTE_ADDR_MASK);
                *pd.add(pd_i) = (gpa & 0x000f_ffff_ffe0_0000) | PDE_PS | leaf_flags;
            }
        }
    }

    /// Load static ELF64 `elf` + initial stack (`argc`, `argv`, `envp`) into the
    /// arena's guest slab and map into `pt`, returning `(entry_rip, initial_rsp, slab_next_gpa)`.
    fn load_elf_into_arena(
        elf: &[u8],
        argv: &[&str],
        arena_host: usize,
        arena_gpa_base: u64,
        mut slab_next_gpa: u64,
        slab_limit_gpa: u64,
        pt: &mut PtBuilder,
    ) -> (u64, u64, u64) {
        assert_eq!(&elf[0..4], b"\x7fELF");
        let entry = read_u64_le(elf, 24);
        let phoff = read_u64_le(elf, 32) as usize;
        let phentsize = read_u16_le(elf, 54) as usize;
        let phnum = read_u16_le(elf, 56) as usize;

        for i in 0..phnum {
            let off = phoff + i * phentsize;
            if read_u32_le(elf, off) != PT_LOAD {
                continue;
            }
            let p_flags = read_u32_le(elf, off + 4);
            let p_offset = read_u64_le(elf, off + 8) as usize;
            let p_vaddr = read_u64_le(elf, off + 16);
            let p_filesz = read_u64_le(elf, off + 32) as usize;
            let p_memsz = read_u64_le(elf, off + 40) as usize;
            if p_memsz == 0 {
                continue;
            }
            let va_start = p_vaddr & !0xfff;
            let page_off = (p_vaddr - va_start) as usize;
            let map_len = (page_off + p_memsz + PAGE - 1) & !(PAGE - 1);
            let num_pages = map_len / PAGE;
            assert!(
                slab_next_gpa + map_len as u64 <= slab_limit_gpa,
                "ELF segment exceeds guest slab"
            );
            let seg_gpa = slab_next_gpa;
            slab_next_gpa += map_len as u64;

            let dst = (arena_host + (seg_gpa - arena_gpa_base) as usize) as *mut u8;
            // SAFETY: Owned arena slice.
            unsafe {
                core::ptr::write_bytes(dst, 0, map_len);
                if p_filesz > 0 {
                    core::ptr::copy_nonoverlapping(
                        elf.as_ptr().add(p_offset),
                        dst.add(page_off),
                        p_filesz,
                    );
                }
            }

            let mut flags = PTE_PRESENT | PTE_USER | PTE_ACCESSED;
            if (p_flags & PF_W) != 0 {
                flags |= PTE_WRITABLE | PTE_DIRTY;
            }
            if (p_flags & PF_X) == 0 {
                flags |= PTE_NX;
            }
            let _ = p_flags & PF_R;
            for p in 0..num_pages {
                pt.map_4k(
                    va_start + (p as u64) * PAGE_U64,
                    seg_gpa + (p as u64) * PAGE_U64,
                    flags,
                    true,
                );
            }
        }

        // Map guest stack at `[K2_GUEST_STACK_TOP - 64 KiB .. K2_GUEST_STACK_TOP)`.
        let stack_len = (K2_GUEST_STACK_PAGES * PAGE_U64) as usize;
        let stack_base_va = K2_GUEST_STACK_TOP - stack_len as u64;
        assert!(slab_next_gpa + stack_len as u64 <= slab_limit_gpa);
        let stack_gpa = slab_next_gpa;
        slab_next_gpa += stack_len as u64;
        let stack_host = (arena_host + (stack_gpa - arena_gpa_base) as usize) as *mut u8;
        // SAFETY: Owned arena slice.
        unsafe {
            core::ptr::write_bytes(stack_host, 0, stack_len);
        }
        for p in 0..K2_GUEST_STACK_PAGES {
            pt.map_4k(
                stack_base_va + p * PAGE_U64,
                stack_gpa + p * PAGE_U64,
                PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_ACCESSED | PTE_DIRTY | PTE_NX,
                true,
            );
        }

        // Populate System V initial stack: argc, argv[], NULL, envp=NULL, auxv=AT_NULL.
        let mut cursor = stack_len;
        let mut str_vas = Vec::with_capacity(argv.len());
        for arg in argv.iter().rev() {
            let bytes = arg.as_bytes();
            cursor -= bytes.len() + 1;
            // SAFETY: Within owned stack buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), stack_host.add(cursor), bytes.len());
                *stack_host.add(cursor + bytes.len()) = 0;
            }
            str_vas.push(stack_base_va + cursor as u64);
        }
        str_vas.reverse();

        cursor &= !0xf;
        let words = 1 + argv.len() + 1 + 1 + 2;
        if !(words * 8).is_multiple_of(16) {
            cursor -= 8;
        }
        let mut frame = Vec::with_capacity(words);
        frame.push(argv.len() as u64);
        frame.extend_from_slice(&str_vas);
        frame.push(0); // argv NULL
        frame.push(0); // envp NULL
        frame.push(0); // AT_NULL
        frame.push(0);
        cursor -= frame.len() * 8;
        for (i, &w) in frame.iter().enumerate() {
            // SAFETY: Within owned stack buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    w.to_le_bytes().as_ptr(),
                    stack_host.add(cursor + i * 8),
                    8,
                );
            }
        }
        let initial_rsp = stack_base_va + cursor as u64;
        assert_eq!(initial_rsp % 16, 0);
        (entry, initial_rsp, slab_next_gpa)
    }

    #[allow(clippy::too_many_arguments)]
    fn setup_vcpu_long_mode(
        vcpu_fd: c_int,
        pml4_gpa: u64,
        gdt_va: u64,
        idt_va: u64,
        tss_va: u64,
        lstar_va: u64,
        kernel_gs_base: u64,
        entry_rip: u64,
        initial_rsp: u64,
    ) -> Result<(), String> {
        let mut sregs = KvmSregs::default();
        ioctl_ptr(vcpu_fd, KVM_GET_SREGS, &mut sregs)?;
        sregs.cs = user_cs_seg();
        let uds = user_ds_seg();
        sregs.ds = uds;
        sregs.es = uds;
        sregs.fs = uds;
        sregs.gs = uds;
        sregs.ss = uds;
        sregs.tr = tss_seg(tss_va);
        sregs.ldt = unusable_seg();
        sregs.gdt = KvmDtable {
            base: gdt_va,
            limit: (9 * 8 - 1) as u16,
            padding: [0; 3],
        };
        sregs.idt = KvmDtable {
            base: idt_va,
            limit: (256 * 16 - 1) as u16,
            padding: [0; 3],
        };
        sregs.cr0 = GUEST_CR0;
        sregs.cr3 = pml4_gpa;
        sregs.cr4 = GUEST_CR4;
        sregs.efer = GUEST_EFER;
        ioctl_ptr(vcpu_fd, KVM_SET_SREGS, &mut sregs)?;

        // Set SYSCALL + SWAPGS MSRs AFTER `KVM_SET_SREGS`.
        let mut msrs = KvmMsrs {
            nmsrs: 6,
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
                    data: lstar_va,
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
                    index: MSR_GS_BASE,
                    reserved: 0,
                    data: 0,
                },
                KvmMsrEntry {
                    index: MSR_KERNEL_GS_BASE,
                    reserved: 0,
                    data: kernel_gs_base,
                },
            ],
        };
        ioctl_ptr(vcpu_fd, KVM_SET_MSRS, &mut msrs)?;

        let mut regs = KvmRegs {
            rip: entry_rip,
            rsp: initial_rsp,
            rflags: 0x2 | eflags::IF,
            ..KvmRegs::default()
        };
        ioctl_ptr(vcpu_fd, KVM_SET_REGS, &mut regs)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Package K2 Arrangement (a): Hosted Rust Executing Directly in KVM Ring 0
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct K2aTrapFrame {
        r15: u64,
        r14: u64,
        r13: u64,
        r12: u64,
        rbp: u64,
        rbx: u64,
        r9: u64,
        r8: u64,
        r10: u64,
        rdx: u64,
        rsi: u64,
        rdi: u64,
        rax: u64,
        r11: u64,
        rcx: u64,
        user_rsp: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct K2aVma {
        start: u64,
        len: u64,
        prot: u64,
        _pad: u64,
    }

    #[repr(C, align(64))]
    struct K2aState {
        // Cache line 0 (+0x00): Per-CPU GS scratch
        ring0_rsp: u64,      // gs:[0]
        saved_user_rsp: u64, // gs:[8]
        state_va: u64,       // gs:[16]
        syscall_fn_va: u64,  // gs:[24]
        pf_fn_va: u64,       // gs:[32]
        _pad0: [u64; 3],

        // Cache line 1 (+0x40): Arena / PT / clock metadata
        arena_host_va: u64,
        pml4_gpa: u64,
        pt_alloc_gpa: u64,
        pt_limit_gpa: u64,
        slab_next_gpa: u64,
        slab_limit_gpa: u64,
        next_mmap_va: u64,
        guest_pid: u64,

        // Cache line 2 (+0x80): Clock & counters
        tsc_mult: u64,
        base_tsc: u64,
        base_ns: u64,
        syscall_ring0_count: u64,
        pf_ring0_count: u64,
        host_vmexit_count: u64,
        exit_code: u64,
        fault_error_va: u64,

        // Cache line 3 (+0xC0): Bluepill host-call mailbox
        host_op: u64, // 1 = write
        host_fd: u64,
        host_len: u64,
        host_ret: i64,
        vma_count: u64,
        fault_error_code: u64,
        _pad3: [u64; 2],

        // VMA table & 4 KiB bounce buffer for host-crossing writes
        vmas: [K2aVma; MAX_VMAS],
        io_buf: [u8; 4096],
    }

    #[inline(always)]
    unsafe fn k2a_gpa_to_u64_ptr(st: *const K2aState, gpa: u64) -> *mut u64 {
        // Arena is mapped 1:1 at `arena_host_va` starting at `GPA = 0`.
        // SAFETY: Caller ensures `gpa` lies inside the 48 MiB arena.
        unsafe { ((*st).arena_host_va.wrapping_add(gpa)) as *mut u64 }
    }

    #[inline(always)]
    unsafe fn k2a_gpa_to_u8_ptr(st: *const K2aState, gpa: u64) -> *mut u8 {
        // SAFETY: Caller ensures `gpa` lies inside the 48 MiB arena.
        unsafe { ((*st).arena_host_va.wrapping_add(gpa)) as *mut u8 }
    }

    #[inline(always)]
    unsafe fn k2a_translate(st: *const K2aState, va: u64) -> (bool, u64, u64) {
        if va >= CANONICAL_USER_MAX {
            return (false, 0, 0);
        }
        let pml4_i = ((va >> 39) & 0x1ff) as usize;
        let pdpt_i = ((va >> 30) & 0x1ff) as usize;
        let pd_i = ((va >> 21) & 0x1ff) as usize;
        let pt_i = ((va >> 12) & 0x1ff) as usize;
        let pu = PTE_PRESENT | PTE_USER;
        // SAFETY: Walks mapped page tables in arena and requires `PTE_USER` at every level.
        unsafe {
            let pml4e =
                core::ptr::read_volatile(k2a_gpa_to_u64_ptr(st, (*st).pml4_gpa).add(pml4_i));
            if (pml4e & pu) != pu {
                return (false, 0, 0);
            }
            let pdpte =
                core::ptr::read_volatile(k2a_gpa_to_u64_ptr(st, pml4e & PTE_ADDR_MASK).add(pdpt_i));
            if (pdpte & pu) != pu {
                return (false, 0, 0);
            }
            let pde =
                core::ptr::read_volatile(k2a_gpa_to_u64_ptr(st, pdpte & PTE_ADDR_MASK).add(pd_i));
            if (pde & pu) != pu || (pde & PDE_PS) != 0 {
                return (false, 0, 0);
            }
            let pte =
                core::ptr::read_volatile(k2a_gpa_to_u64_ptr(st, pde & PTE_ADDR_MASK).add(pt_i));
            if (pte & pu) != pu {
                return (false, 0, 0);
            }
            let gpa = (pte & PTE_ADDR_MASK) | (va & 0xfff);
            (true, gpa, pte)
        }
    }

    #[inline(always)]
    unsafe fn k2a_alloc_pt_page(st: *mut K2aState) -> u64 {
        // SAFETY: Operates on owned Ring-0 arena PT allocator.
        unsafe {
            let next = (*st).pt_alloc_gpa;
            if next.wrapping_add(PAGE_U64) > (*st).pt_limit_gpa {
                return 0;
            }
            (*st).pt_alloc_gpa = next.wrapping_add(PAGE_U64);
            let ptr = k2a_gpa_to_u64_ptr(st, next);
            let mut i = 0usize;
            while i < 512 {
                core::ptr::write_volatile(ptr.add(i), 0);
                i += 1;
            }
            next
        }
    }

    #[inline(always)]
    unsafe fn k2a_map_user_page(
        st: *mut K2aState,
        va: u64,
        leaf_gpa: u64,
        leaf_flags: u64,
    ) -> bool {
        let pml4_i = ((va >> 39) & 0x1ff) as usize;
        let pdpt_i = ((va >> 30) & 0x1ff) as usize;
        let pd_i = ((va >> 21) & 0x1ff) as usize;
        let pt_i = ((va >> 12) & 0x1ff) as usize;
        let bflags = PTE_PRESENT | PTE_WRITABLE | PTE_USER;
        // SAFETY: Walks & populates page tables inside owned arena.
        unsafe {
            let pml4 = k2a_gpa_to_u64_ptr(st, (*st).pml4_gpa);
            let mut pml4e = core::ptr::read_volatile(pml4.add(pml4_i));
            if (pml4e & PTE_PRESENT) == 0 {
                let ng = k2a_alloc_pt_page(st);
                if ng == 0 {
                    return false;
                }
                pml4e = ng | bflags;
                core::ptr::write_volatile(pml4.add(pml4_i), pml4e);
            }
            let pdpt = k2a_gpa_to_u64_ptr(st, pml4e & PTE_ADDR_MASK);
            let mut pdpte = core::ptr::read_volatile(pdpt.add(pdpt_i));
            if (pdpte & PTE_PRESENT) == 0 {
                let ng = k2a_alloc_pt_page(st);
                if ng == 0 {
                    return false;
                }
                pdpte = ng | bflags;
                core::ptr::write_volatile(pdpt.add(pdpt_i), pdpte);
            }
            let pd = k2a_gpa_to_u64_ptr(st, pdpte & PTE_ADDR_MASK);
            let mut pde = core::ptr::read_volatile(pd.add(pd_i));
            if (pde & PTE_PRESENT) == 0 {
                let ng = k2a_alloc_pt_page(st);
                if ng == 0 {
                    return false;
                }
                pde = ng | bflags;
                core::ptr::write_volatile(pd.add(pd_i), pde);
            }
            let pt = k2a_gpa_to_u64_ptr(st, pde & PTE_ADDR_MASK);
            core::ptr::write_volatile(pt.add(pt_i), (leaf_gpa & PTE_ADDR_MASK) | leaf_flags);
            true
        }
    }

    #[inline(always)]
    unsafe fn k2a_unmap_user_range(st: *mut K2aState, start: u64, len: u64) {
        if start >= CANONICAL_USER_MAX || len == 0 || len > CANONICAL_USER_MAX.wrapping_sub(start) {
            return;
        }
        let end = start.wrapping_add(len);
        let mut va = start;
        let pu = PTE_PRESENT | PTE_USER;
        // SAFETY: Clears user leaf PTEs in arena and invalidates TLB via `invlpg`.
        unsafe {
            while va < end {
                let pml4_i = ((va >> 39) & 0x1ff) as usize;
                let pdpt_i = ((va >> 30) & 0x1ff) as usize;
                let pd_i = ((va >> 21) & 0x1ff) as usize;
                let pt_i = ((va >> 12) & 0x1ff) as usize;
                let pml4e =
                    core::ptr::read_volatile(k2a_gpa_to_u64_ptr(st, (*st).pml4_gpa).add(pml4_i));
                if (pml4e & pu) == pu {
                    let pdpte = core::ptr::read_volatile(
                        k2a_gpa_to_u64_ptr(st, pml4e & PTE_ADDR_MASK).add(pdpt_i),
                    );
                    if (pdpte & pu) == pu {
                        let pde = core::ptr::read_volatile(
                            k2a_gpa_to_u64_ptr(st, pdpte & PTE_ADDR_MASK).add(pd_i),
                        );
                        if (pde & pu) == pu && (pde & PDE_PS) == 0 {
                            let pt = k2a_gpa_to_u64_ptr(st, pde & PTE_ADDR_MASK);
                            if (core::ptr::read_volatile(pt.add(pt_i)) & pu) == pu {
                                core::ptr::write_volatile(pt.add(pt_i), 0);
                                asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags));
                            }
                        }
                    }
                }
                va = va.wrapping_add(PAGE_U64);
            }
        }
    }

    /// Hosted Rust `#PF` handler executed directly in KVM guest Ring 0 (0 VMEXITs).
    #[inline(never)]
    extern "C" fn k2a_handle_pagefault(st: *mut K2aState, fault_va: u64, err_code: u64) -> u64 {
        // SAFETY: Runs in KVM Ring 0 with `st` mapped 1:1 at Host VA == Guest VA.
        unsafe {
            // Only resolve not-present (`bit 0 == 0`) faults in user canonical space.
            if (err_code & 1) != 0 || fault_va >= CANONICAL_USER_MAX {
                (*st).fault_error_va = fault_va;
                (*st).fault_error_code = err_code;
                return 1;
            }
            let page_va = fault_va & !0xfffu64;
            let count = (*st).vma_count as usize;
            let mut i = 0usize;
            while i < count && i < MAX_VMAS {
                let vma = core::ptr::read_volatile((*st).vmas.as_ptr().add(i));
                if vma.len > 0 && page_va >= vma.start && page_va < vma.start.wrapping_add(vma.len)
                {
                    if ((err_code & 2) != 0 && (vma.prot & 2) == 0)
                        || ((err_code & 16) != 0 && (vma.prot & 4) == 0)
                    {
                        (*st).fault_error_va = fault_va;
                        (*st).fault_error_code = err_code;
                        return 1;
                    }
                    let gpa = (*st).slab_next_gpa;
                    if gpa.wrapping_add(PAGE_U64) > (*st).slab_limit_gpa {
                        (*st).fault_error_va = fault_va;
                        (*st).fault_error_code = err_code | 0x10000;
                        return 1;
                    }
                    (*st).slab_next_gpa = gpa.wrapping_add(PAGE_U64);
                    let mut flags = PTE_PRESENT | PTE_USER | PTE_ACCESSED;
                    if (vma.prot & 2) != 0 {
                        flags |= PTE_WRITABLE | PTE_DIRTY;
                    }
                    if (vma.prot & 4) == 0 {
                        flags |= PTE_NX;
                    }
                    if !k2a_map_user_page(st, page_va, gpa, flags) {
                        (*st).fault_error_va = fault_va;
                        (*st).fault_error_code = err_code | 0x20000;
                        return 1;
                    }
                    (*st).pf_ring0_count = (*st).pf_ring0_count.wrapping_add(1);
                    return 0;
                }
                i += 1;
            }
            (*st).fault_error_va = fault_va;
            (*st).fault_error_code = err_code;
            1
        }
    }

    /// Hosted Rust syscall dispatcher executed directly in KVM guest Ring 0:
    /// - `getpid`, `clock_gettime`, `mmap`, `munmap`: 0 VMEXITs.
    /// - `write`: bluepill VMEXIT (`out 0x81, al`) to host thread and resume.
    /// - `exit_group`: final VMEXIT (`out 0x82, al`).
    #[inline(never)]
    extern "C" fn k2a_handle_syscall(st: *mut K2aState, f: *mut K2aTrapFrame) {
        // SAFETY: Runs in KVM Ring 0 with `st` & `f` mapped 1:1 at Host VA == Guest VA.
        unsafe {
            let nr = (*f).rax;
            (*st).syscall_ring0_count = (*st).syscall_ring0_count.wrapping_add(1);
            match nr {
                SYS_GETPID => {
                    (*f).rax = (*st).guest_pid;
                }
                SYS_CLOCK_GETTIME => {
                    let lo: u32;
                    let hi: u32;
                    asm!(
                        "lfence",
                        "rdtsc",
                        out("eax") lo,
                        out("edx") hi,
                        options(nostack, preserves_flags)
                    );
                    let now_tsc = ((hi as u64) << 32) | (lo as u64);
                    let dt = now_tsc.saturating_sub((*st).base_tsc);
                    let prod = (dt as u128).wrapping_mul((*st).tsc_mult as u128);
                    let ns = (*st).base_ns.wrapping_add((prod >> 32) as u64);
                    let tv_sec = ns / 1_000_000_000;
                    let tv_nsec = ns % 1_000_000_000;

                    let ts_va = (*f).rsi;
                    if (ts_va & 7) == 0 && (ts_va & 0xfff) <= (PAGE_U64 - 16) {
                        let (ok, gpa, pte) = k2a_translate(st, ts_va);
                        if ok && (pte & PTE_WRITABLE) != 0 {
                            let dst = k2a_gpa_to_u64_ptr(st, gpa);
                            core::ptr::write_volatile(dst, tv_sec);
                            core::ptr::write_volatile(dst.add(1), tv_nsec);
                            (*f).rax = 0;
                            return;
                        }
                    }
                    let sec_b = tv_sec.to_le_bytes();
                    let nsec_b = tv_nsec.to_le_bytes();
                    let mut off = 0u64;
                    while off < 16 {
                        let (ok, gpa, pte) = k2a_translate(st, ts_va.wrapping_add(off));
                        if !ok || (pte & PTE_WRITABLE) == 0 {
                            (*f).rax = (-14i64) as u64;
                            return;
                        }
                        let byte = if off < 8 {
                            *sec_b.as_ptr().add(off as usize)
                        } else {
                            *nsec_b.as_ptr().add((off - 8) as usize)
                        };
                        core::ptr::write_volatile(k2a_gpa_to_u8_ptr(st, gpa), byte);
                        off += 1;
                    }
                    (*f).rax = 0;
                }
                SYS_MMAP => {
                    let len = (*f).rsi;
                    let prot = (*f).rdx;
                    if len == 0 {
                        (*f).rax = (-22i64) as u64;
                        return;
                    }
                    let aligned = len.wrapping_add(PAGE_U64 - 1) & !(PAGE_U64 - 1);
                    let base = (*st).next_mmap_va;
                    (*st).next_mmap_va = base.wrapping_add(aligned);
                    let idx = (*st).vma_count as usize;
                    if idx < MAX_VMAS {
                        let vma_ptr = (*st).vmas.as_mut_ptr().add(idx);
                        core::ptr::write_volatile(
                            vma_ptr,
                            K2aVma {
                                start: base,
                                len: aligned,
                                prot,
                                _pad: 0,
                            },
                        );
                        (*st).vma_count = (idx + 1) as u64;
                        (*f).rax = base;
                    } else {
                        (*f).rax = (-12i64) as u64;
                    }
                }
                SYS_MUNMAP => {
                    let addr = (*f).rdi;
                    let len = (*f).rsi;
                    let aligned = len.wrapping_add(PAGE_U64 - 1) & !(PAGE_U64 - 1);
                    k2a_unmap_user_range(st, addr, aligned);
                    let count = (*st).vma_count as usize;
                    let mut i = 0usize;
                    while i < count && i < MAX_VMAS {
                        let p = (*st).vmas.as_mut_ptr().add(i);
                        let v = core::ptr::read_volatile(p);
                        if v.start == addr && v.len == aligned {
                            core::ptr::write_volatile(
                                p,
                                K2aVma {
                                    start: v.start,
                                    len: 0,
                                    prot: v.prot,
                                    _pad: 0,
                                },
                            );
                            break;
                        }
                        i += 1;
                    }
                    (*f).rax = 0;
                }
                SYS_WRITE => {
                    let fd = (*f).rdi;
                    let buf_va = (*f).rsi;
                    let count = (*f).rdx;
                    if count == 0 {
                        (*f).rax = 0;
                        return;
                    }
                    let mut done = 0u64;
                    while done < count {
                        let rem = count.wrapping_sub(done);
                        let chunk = if rem > 4096 { 4096 } else { rem };
                        let mut copied = 0u64;
                        while copied < chunk {
                            let cur_va = buf_va.wrapping_add(done).wrapping_add(copied);
                            let (ok, gpa, _) = k2a_translate(st, cur_va);
                            if !ok {
                                (*f).rax = (-14i64) as u64;
                                return;
                            }
                            let page_rem = PAGE_U64.wrapping_sub(cur_va & 0xfff);
                            let left = chunk.wrapping_sub(copied);
                            let step = if left > page_rem { page_rem } else { left };
                            let src = k2a_gpa_to_u8_ptr(st, gpa);
                            let dst = (*st).io_buf.as_mut_ptr().add(copied as usize);
                            let mut k = 0usize;
                            while k < step as usize {
                                core::ptr::write_volatile(
                                    dst.add(k),
                                    core::ptr::read_volatile(src.add(k)),
                                );
                                k += 1;
                            }
                            copied = copied.wrapping_add(step);
                        }
                        core::ptr::write_volatile(&mut (*st).host_op, 1);
                        core::ptr::write_volatile(&mut (*st).host_fd, fd);
                        core::ptr::write_volatile(&mut (*st).host_len, chunk);
                        // Bluepill host-crossing VMEXIT -> host executes real `write` & resumes!
                        asm!(
                            "out dx, al",
                            in("dx") PORT_HOST_CALL,
                            in("al") 1u8,
                            options(nostack, preserves_flags)
                        );
                        let r = core::ptr::read_volatile(&(*st).host_ret);
                        if r < 0 {
                            (*f).rax = r as u64;
                            return;
                        }
                        done = done.wrapping_add(r as u64);
                        if (r as u64) < chunk {
                            break;
                        }
                    }
                    (*f).rax = done;
                }
                SYS_EXIT_GROUP => {
                    core::ptr::write_volatile(&mut (*st).exit_code, (*f).rdi);
                    loop {
                        asm!(
                            "out dx, al",
                            in("dx") PORT_EXIT,
                            in("al") 0u8,
                            options(nostack, preserves_flags)
                        );
                    }
                }
                _ => {
                    (*f).rax = (-38i64) as u64;
                }
            }
        }
    }

    #[unsafe(naked)]
    extern "C" fn k2a_lstar_trampoline() {
        naked_asm!(
            "swapgs",
            "mov gs:[8], rsp",
            "mov rsp, gs:[0]",
            "push qword ptr gs:[8]", // user_rsp
            "push rcx",              // user rip
            "push r11",              // user rflags
            "push rax",
            "push rdi",
            "push rsi",
            "push rdx",
            "push r10",
            "push r8",
            "push r9",
            "push rbx",
            "push rbp",
            "push r12",
            "push r13",
            "push r14",
            "push r15", // 16 pushes = 128B (RSP 16B-aligned; points to K2aTrapFrame)
            "mov rsi, rsp",
            // Save all 16 guest XMM registers (256B, preserves 16B alignment) because
            // hosted Rust (`+sse,+sse2`) may emit SSE2 instructions in Ring 0.
            "sub rsp, 256",
            "movaps [rsp + 0], xmm0",
            "movaps [rsp + 16], xmm1",
            "movaps [rsp + 32], xmm2",
            "movaps [rsp + 48], xmm3",
            "movaps [rsp + 64], xmm4",
            "movaps [rsp + 80], xmm5",
            "movaps [rsp + 96], xmm6",
            "movaps [rsp + 112], xmm7",
            "movaps [rsp + 128], xmm8",
            "movaps [rsp + 144], xmm9",
            "movaps [rsp + 160], xmm10",
            "movaps [rsp + 176], xmm11",
            "movaps [rsp + 192], xmm12",
            "movaps [rsp + 208], xmm13",
            "movaps [rsp + 224], xmm14",
            "movaps [rsp + 240], xmm15",
            "mov rdi, gs:[16]",
            "call qword ptr gs:[24]",
            "movaps xmm0, [rsp + 0]",
            "movaps xmm1, [rsp + 16]",
            "movaps xmm2, [rsp + 32]",
            "movaps xmm3, [rsp + 48]",
            "movaps xmm4, [rsp + 64]",
            "movaps xmm5, [rsp + 80]",
            "movaps xmm6, [rsp + 96]",
            "movaps xmm7, [rsp + 112]",
            "movaps xmm8, [rsp + 128]",
            "movaps xmm9, [rsp + 144]",
            "movaps xmm10, [rsp + 160]",
            "movaps xmm11, [rsp + 176]",
            "movaps xmm12, [rsp + 192]",
            "movaps xmm13, [rsp + 208]",
            "movaps xmm14, [rsp + 224]",
            "movaps xmm15, [rsp + 240]",
            "add rsp, 256",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            "pop r9",
            "pop r8",
            "pop r10",
            "pop rdx",
            "pop rsi",
            "pop rdi",
            "pop rax",
            "pop r11",
            "pop rcx",
            "pop rsp",
            "swapgs",
            "sysretq",
        );
    }

    #[unsafe(naked)]
    extern "C" fn k2a_pf_trampoline() {
        naked_asm!(
            "test byte ptr [rsp + 16], 3", // Ensure fault came from Ring 3 before swapgs
            "jz 2f",
            "swapgs",
            "cld",
            "push rax",
            "push rcx",
            "push rdx",
            "push rsi",
            "push rdi",
            "push r8",
            "push r9",
            "push r10",
            "push r11",
            "sub rsp, 8", // 48B CPU frame + 72B pushes + 8B pad = 128B (16B-aligned)
            "mov rdx, [rsp + 80]",
            "sub rsp, 256",
            "movaps [rsp + 0], xmm0",
            "movaps [rsp + 16], xmm1",
            "movaps [rsp + 32], xmm2",
            "movaps [rsp + 48], xmm3",
            "movaps [rsp + 64], xmm4",
            "movaps [rsp + 80], xmm5",
            "movaps [rsp + 96], xmm6",
            "movaps [rsp + 112], xmm7",
            "movaps [rsp + 128], xmm8",
            "movaps [rsp + 144], xmm9",
            "movaps [rsp + 160], xmm10",
            "movaps [rsp + 176], xmm11",
            "movaps [rsp + 192], xmm12",
            "movaps [rsp + 208], xmm13",
            "movaps [rsp + 224], xmm14",
            "movaps [rsp + 240], xmm15",
            "mov rdi, gs:[16]",
            "mov rsi, cr2",
            "call qword ptr gs:[32]",
            "movaps xmm0, [rsp + 0]",
            "movaps xmm1, [rsp + 16]",
            "movaps xmm2, [rsp + 32]",
            "movaps xmm3, [rsp + 48]",
            "movaps xmm4, [rsp + 64]",
            "movaps xmm5, [rsp + 80]",
            "movaps xmm6, [rsp + 96]",
            "movaps xmm7, [rsp + 112]",
            "movaps xmm8, [rsp + 128]",
            "movaps xmm9, [rsp + 144]",
            "movaps xmm10, [rsp + 160]",
            "movaps xmm11, [rsp + 176]",
            "movaps xmm12, [rsp + 192]",
            "movaps xmm13, [rsp + 208]",
            "movaps xmm14, [rsp + 224]",
            "movaps xmm15, [rsp + 240]",
            "add rsp, 256",
            "test rax, rax",
            "jnz 2f",
            "add rsp, 8",
            "pop r11",
            "pop r10",
            "pop r9",
            "pop r8",
            "pop rdi",
            "pop rsi",
            "pop rdx",
            "pop rcx",
            "pop rax",
            "add rsp, 8",
            "swapgs",
            "iretq",
            "2:",
            "mov al, 1",
            "out 0x83, al",
            "jmp 2b",
        );
    }

    #[unsafe(naked)]
    extern "C" fn k2a_exc_default_trampoline() {
        naked_asm!("2:", "mov al, 2", "out 0x83, al", "jmp 2b");
    }

    /// Parse `/proc/self/maps` for all `r--p` and `r-xp` segments of `/proc/self/exe`
    /// so K2(a) maps the hosted Rust binary's own code and read-only data 1:1 into KVM.
    fn collect_self_exe_segments() -> Result<Vec<(u64, u64, bool)>, String> {
        let exe =
            fs::read_link("/proc/self/exe").map_err(|e| format!("readlink /proc/self/exe: {e}"))?;
        let exe_str = exe.to_string_lossy().into_owned();
        let maps = fs::read_to_string("/proc/self/maps")
            .map_err(|e| format!("read /proc/self/maps: {e}"))?;
        let mut segs = Vec::new();
        for line in maps.lines() {
            let mut parts = line.split_whitespace();
            let Some(range) = parts.next() else { continue };
            let Some(perms) = parts.next() else { continue };
            let _offset = parts.next();
            let _dev = parts.next();
            let _inode = parts.next();
            let path = parts.collect::<Vec<_>>().join(" ");
            if path != exe_str {
                continue;
            }
            let is_rx = perms == "r-xp";
            let is_ro = perms == "r--p";
            if !is_rx && !is_ro {
                continue;
            }
            let Some((s_hex, e_hex)) = range.split_once('-') else {
                continue;
            };
            let start = u64::from_str_radix(s_hex, 16).map_err(|e| format!("parse start: {e}"))?;
            let end = u64::from_str_radix(e_hex, 16).map_err(|e| format!("parse end: {e}"))?;
            if end > start {
                segs.push((start, end - start, is_rx));
            }
        }
        if segs.is_empty() {
            return Err(format!("no r-xp/r--p mappings found for {exe_str}"));
        }
        Ok(segs)
    }

    struct K2RunResult {
        stdout: String,
        vmexits: u64,
        ring0_syscalls: u64,
        ring0_pfs: u64,
        ring_ios: u64,
        host_wall_ns: u64,
    }

    fn run_k2a_guest(
        elf: &[u8],
        argv: &[&str],
        devnull: &File,
        pretouch_slab: bool,
    ) -> Result<K2RunResult, String> {
        let (_kvm_fd, vm_fd, vcpu_fd, run_map, tsc_mult) = open_kvm_vm_and_vcpu()?;

        // Slot 0: 48 MiB RW arena at GPA 0..48 MiB, mapped 1:1 at Guest VA == Host VA.
        const ARENA_SIZE: usize = 48 * 1024 * 1024;
        let arena = MmapRegion::alloc_anon(ARENA_SIZE)?;
        let arena_va = arena.base_usize() as u64;
        if arena_va < 0x0000_0001_0000_0000 {
            return Err(format!("unexpected low arena_va 0x{arena_va:x}"));
        }
        register_memslot(vm_fd.as_raw_fd(), 0, 0, ARENA_SIZE as u64, arena_va, 0)?;

        // Arena layout (GPA offsets == VA offsets from `arena_va`):
        //   0x0000_0000: GDT (+0x000), TSS (+0x100)
        //   0x0000_1000: IDT (4 KiB)
        //   0x0000_2000: K2aState (~8 KiB)
        //   0x0001_0000..0x0002_0000: Ring-0 stack (64 KiB, top = +0x20000)
        //   0x0002_0000..0x0040_0000: Page-table arena (~3.8 MiB)
        //   0x0040_0000..0x0300_0000: Guest RAM slab (44 MiB)
        let gdt_off = 0x0000usize;
        let tss_off = 0x0100usize;
        let idt_off = 0x1000usize;
        let state_off = 0x2000usize;
        let rsp0_off = 0x2_0000usize;
        let pt_start_gpa = 0x0002_0000u64;
        let pt_limit_gpa = 0x0040_0000u64;
        let slab_start_gpa = 0x0040_0000u64;
        let slab_limit_gpa = ARENA_SIZE as u64;

        let gdt_va = arena_va + gdt_off as u64;
        let tss_va = arena_va + tss_off as u64;
        let idt_va = arena_va + idt_off as u64;
        let state_va = arena_va + state_off as u64;
        let rsp0_va = arena_va + rsp0_off as u64;

        let lstar_va = k2a_lstar_trampoline as *const () as usize as u64;
        let pf_va = k2a_pf_trampoline as *const () as usize as u64;
        let exc_va = k2a_exc_default_trampoline as *const () as usize as u64;
        let syscall_fn_va = k2a_handle_syscall as *const () as usize as u64;
        let pf_fn_va = k2a_handle_pagefault as *const () as usize as u64;

        init_gdt_and_tss(
            arena.base_usize() + gdt_off,
            arena.base_usize() + tss_off,
            tss_va,
            rsp0_va,
        );
        init_idt_entries(arena.base_usize() + idt_off, pf_va, exc_va);

        let mut pt = PtBuilder::new(arena.base_usize(), 0, pt_start_gpa, pt_limit_gpa);

        // Map entire 48 MiB arena 1:1 at `Guest VA == Host VA` (supervisor-only RW NX).
        let arena_pages = ARENA_SIZE / PAGE;
        for p in 0..arena_pages {
            let off = (p as u64) * PAGE_U64;
            pt.map_4k(
                arena_va + off,
                off,
                PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED | PTE_DIRTY | PTE_NX,
                false,
            );
        }

        // Map the hosted Rust binary's own `.text` and `.rodata` segments 1:1 at `Guest VA == Host VA`!
        let exe_segs = collect_self_exe_segments()?;
        let mut next_exe_gpa = 0x0400_0000u64; // 64 MiB
        for (idx, &(seg_va, seg_len, is_rx)) in exe_segs.iter().enumerate() {
            if seg_va < 0x0000_0001_0000_0000 {
                return Err(format!(
                    "host binary segment 0x{seg_va:x} overlaps guest low VA window"
                ));
            }
            let slot = (idx + 1) as u32;
            register_memslot(
                vm_fd.as_raw_fd(),
                slot,
                next_exe_gpa,
                seg_len,
                seg_va,
                KVM_MEM_READONLY,
            )?;
            let leaf_flags = if is_rx {
                PTE_PRESENT | PTE_ACCESSED
            } else {
                PTE_PRESENT | PTE_ACCESSED | PTE_NX
            };
            let pages = (seg_len / PAGE_U64) as usize;
            for p in 0..pages {
                let off = (p as u64) * PAGE_U64;
                pt.map_4k(seg_va + off, next_exe_gpa + off, leaf_flags, false);
            }
            next_exe_gpa += seg_len;
        }

        // Load freestanding `scoreboard_guest` ELF64 into guest user VA space.
        let (entry_rip, initial_rsp, slab_after_load) = load_elf_into_arena(
            elf,
            argv,
            arena.base_usize(),
            0,
            slab_start_gpa,
            slab_limit_gpa,
            &mut pt,
        );
        if pretouch_slab {
            // Pre-populate the first 8 MiB of the guest slab so host NPT/EPT faults are
            // already backed in host RAM, isolating pure guest Ring 3 <-> Ring 0 `#PF` cost.
            let touch_end = (slab_after_load + 8 * 1024 * 1024).min(slab_limit_gpa);
            let mut off = slab_after_load;
            while off < touch_end {
                // SAFETY: Within owned 48 MiB arena.
                unsafe {
                    core::ptr::write_volatile((arena.base_usize() + off as usize) as *mut u8, 0);
                }
                off += PAGE_U64;
            }
        }

        let st_ptr = (arena.base_usize() + state_off) as *mut K2aState;
        // Fresh KVM vCPUs initialize guest TSC near 0 (not host TSC); use base_tsc = 0
        // so `now_tsc - base_tsc` is always monotonic and strictly positive.
        let base_tsc = 0u64;
        // SAFETY: `st_ptr` is page-aligned inside owned 48 MiB arena.
        unsafe {
            (*st_ptr).ring0_rsp = rsp0_va;
            (*st_ptr).saved_user_rsp = 0;
            (*st_ptr).state_va = state_va;
            (*st_ptr).syscall_fn_va = syscall_fn_va;
            (*st_ptr).pf_fn_va = pf_fn_va;
            (*st_ptr).arena_host_va = arena_va;
            (*st_ptr).pml4_gpa = pt.pml4_gpa;
            (*st_ptr).pt_alloc_gpa = pt.next_pt_gpa;
            (*st_ptr).pt_limit_gpa = pt_limit_gpa;
            (*st_ptr).slab_next_gpa = slab_after_load;
            (*st_ptr).slab_limit_gpa = slab_limit_gpa;
            (*st_ptr).next_mmap_va = K2_GUEST_MMAP_BASE;
            (*st_ptr).guest_pid = 4242;
            (*st_ptr).tsc_mult = tsc_mult;
            (*st_ptr).base_tsc = base_tsc;
            (*st_ptr).base_ns = 1_000_000_000; // non-zero monotonic epoch
            (*st_ptr).syscall_ring0_count = 0;
            (*st_ptr).pf_ring0_count = 0;
            (*st_ptr).host_vmexit_count = 0;
            (*st_ptr).exit_code = 0;
            (*st_ptr).vma_count = 0;
        }

        setup_vcpu_long_mode(
            vcpu_fd.as_raw_fd(),
            pt.pml4_gpa,
            gdt_va,
            idt_va,
            tss_va,
            lstar_va,
            state_va,
            entry_rip,
            initial_rsp,
        )?;

        let mut stdout = Vec::new();
        let mut vmexits = 0u64;
        let run_base = run_map.base_usize();
        let wall_start = Instant::now();

        loop {
            let rc = ioctl_val(vcpu_fd.as_raw_fd(), KVM_RUN, 0);
            if let Err(e) = rc {
                return Err(format!("K2(a) KVM_RUN failed: {e}"));
            }
            // SAFETY: Valid `kvm_run` offsets per Linux KVM UAPI.
            let reason = unsafe { *((run_base + KVM_RUN_OFF_EXIT_REASON) as *const u32) };
            match reason {
                KVM_EXIT_INTR => continue,
                KVM_EXIT_IO => {
                    vmexits += 1;
                    // SAFETY: Valid `kvm_run.io.port` offset.
                    let port = unsafe { *((run_base + KVM_RUN_OFF_IO_PORT) as *const u16) };
                    match port {
                        PORT_HOST_CALL => {
                            // SAFETY: Reading mailbox written by Ring 0 before `out 0x81`.
                            unsafe {
                                let op = core::ptr::read_volatile(&(*st_ptr).host_op);
                                let fd = core::ptr::read_volatile(&(*st_ptr).host_fd);
                                let len = (core::ptr::read_volatile(&(*st_ptr).host_len) as usize)
                                    .min(4096);
                                let ret: i64 = if op == 1 {
                                    let slice =
                                        core::slice::from_raw_parts((*st_ptr).io_buf.as_ptr(), len);
                                    if fd == 1 {
                                        stdout.extend_from_slice(slice);
                                        len as i64
                                    } else if fd == 2 {
                                        write(
                                            devnull.as_raw_fd(),
                                            slice.as_ptr().cast::<c_void>(),
                                            len,
                                        ) as i64
                                    } else {
                                        -9 // -EBADF
                                    }
                                } else {
                                    -38
                                };
                                core::ptr::write_volatile(&mut (*st_ptr).host_ret, ret);
                            }
                        }
                        PORT_EXIT => {
                            // SAFETY: Reading exit counters after Ring-0 `out 0x82`.
                            let (exit_code, sc, pf) = unsafe {
                                (
                                    core::ptr::read_volatile(&(*st_ptr).exit_code),
                                    core::ptr::read_volatile(&(*st_ptr).syscall_ring0_count),
                                    core::ptr::read_volatile(&(*st_ptr).pf_ring0_count),
                                )
                            };
                            if exit_code != 0 {
                                return Err(format!("K2(a) guest exited with code {exit_code}"));
                            }
                            return Ok(K2RunResult {
                                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                                vmexits,
                                ring0_syscalls: sc,
                                ring0_pfs: pf,
                                ring_ios: 0,
                                host_wall_ns: wall_start.elapsed().as_nanos() as u64,
                            });
                        }
                        PORT_ERR => {
                            // SAFETY: Diagnostic read.
                            let (fva, ferr) = unsafe {
                                (
                                    core::ptr::read_volatile(&(*st_ptr).fault_error_va),
                                    core::ptr::read_volatile(&(*st_ptr).fault_error_code),
                                )
                            };
                            return Err(format!(
                                "K2(a) Ring-0 unhandled exception/fault: va=0x{fva:x} err=0x{ferr:x}"
                            ));
                        }
                        other => return Err(format!("K2(a) unexpected IO port 0x{other:x}")),
                    }
                }
                other => return Err(format!("K2(a) unexpected KVM_EXIT reason {other}")),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Package K2 Arrangement (b): Freestanding Ring-0 Kernel + Shared I/O Ring
    // -----------------------------------------------------------------------

    const K2B_DIRECT_MAP_BASE: u64 = 0xffff_8000_0000_0000;
    const K2B_KERNEL_VA: u64 = 0xffff_ffff_8020_0000;
    const K2B_KERNEL_GPA: u64 = 0x0020_0000;
    const K2B_SHARED_GPA: u64 = 0x0001_0000;
    const K2B_IO_RING_GPA: u64 = 0x0001_1000;

    #[repr(C)]
    struct K2bShared {
        // Cache line 0 (+0x00)
        ring0_rsp: u64,
        saved_user_rsp: u64,
        state_va: u64,
        _pad0: [u64; 5],
        // Cache line 1 (+0x40)
        pml4_gpa: u64,
        pt_alloc_gpa: u64,
        pt_limit_gpa: u64,
        slab_next_gpa: u64,
        slab_limit_gpa: u64,
        next_mmap_va: u64,
        guest_pid: u64,
        tsc_mult: u64,
        // Cache line 2 (+0x80)
        base_tsc: u64,
        base_ns: u64,
        syscall_ring0_count: u64,
        pf_ring0_count: u64,
        ring_io_count: u64,
        exit_code: u64,
        fault_error_va: u64,
        fault_error_code: u64,
        // Cache line 3 (+0xC0)
        vma_count: u64,
        _pad3: [u64; 7],
        // +0x100
        vmas: [K2aVma; MAX_VMAS],
    }

    #[repr(C)]
    struct K2bIoRing {
        // Cache line 0 (+0x00)
        sq_tail: AtomicU64,
        _pad_sq: [u64; 7],
        // Cache line 1 (+0x40)
        cq_head: AtomicU64,
        _pad_cq: [u64; 7],
        // Cache line 2 (+0x80)
        op: u64,
        fd: u64,
        len: u64,
        ret: i64,
        _pad_desc: [u64; 4],
        _pad_align: [u64; 8],
        // +0x100
        data: [u8; 3840],
    }

    struct IoPollerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<Vec<u8>>>,
    }

    impl IoPollerGuard {
        fn stop_and_collect(mut self) -> Vec<u8> {
            self.stop.store(true, Ordering::Release);
            self.handle
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_default()
        }
    }

    impl Drop for IoPollerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn run_k2b_guest(
        elf: &[u8],
        argv: &[&str],
        k2b_kernel_bin: &[u8],
        devnull: &File,
        pretouch_slab: bool,
    ) -> Result<K2RunResult, String> {
        let (_kvm_fd, vm_fd, vcpu_fd, run_map, tsc_mult) = open_kvm_vm_and_vcpu()?;

        // Single 64 MiB contiguous physical RAM slot at GPA 0..64 MiB:
        //   0x0000_0000: GDT (+0x000), TSS (+0x100)
        //   0x0000_1000: IDT (4 KiB)
        //   0x0001_0000: K2bShared (4 KiB)
        //   0x0001_1000: K2bIoRing (4 KiB, shared lock-free Host I/O Ring)
        //   0x0002_0000..0x0004_0000: Ring-0 stack (128 KiB, top = 0x0004_0000)
        //   0x0020_0000..0x0040_0000: Freestanding k2b_kernel.bin (2 MiB window)
        //   0x0040_0000..0x0080_0000: Page-table arena (4 MiB)
        //   0x0080_0000..0x0400_0000: Guest RAM slab (56 MiB)
        const RAM_SIZE: usize = 64 * 1024 * 1024;
        let ram = MmapRegion::alloc_anon(RAM_SIZE)?;
        register_memslot(
            vm_fd.as_raw_fd(),
            0,
            0,
            RAM_SIZE as u64,
            ram.base_usize() as u64,
            0,
        )?;

        assert!(
            k2b_kernel_bin.len() <= 2 * 1024 * 1024,
            "k2b kernel image exceeds 2 MiB window"
        );
        // SAFETY: Copy freestanding kernel image to GPA `0x0020_0000`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                k2b_kernel_bin.as_ptr(),
                (ram.base_usize() + K2B_KERNEL_GPA as usize) as *mut u8,
                k2b_kernel_bin.len(),
            );
        }

        let gdt_va = K2B_DIRECT_MAP_BASE;
        let tss_va = K2B_DIRECT_MAP_BASE + 0x100;
        let idt_va = K2B_DIRECT_MAP_BASE + 0x1000;
        let state_va = K2B_DIRECT_MAP_BASE + K2B_SHARED_GPA;
        let rsp0_va = K2B_DIRECT_MAP_BASE + 0x0004_0000;

        init_gdt_and_tss(ram.base_usize(), ram.base_usize() + 0x100, tss_va, rsp0_va);
        // Entry table at offset +0x00 (LSTAR), +0x10 (#PF), +0x20 (default exc).
        init_idt_entries(
            ram.base_usize() + 0x1000,
            K2B_KERNEL_VA + 0x10,
            K2B_KERNEL_VA + 0x20,
        );

        let pt_start_gpa = 0x0040_0000u64;
        let pt_limit_gpa = 0x0080_0000u64;
        let slab_start_gpa = 0x0080_0000u64;
        let slab_limit_gpa = RAM_SIZE as u64;

        let mut pt = PtBuilder::new(ram.base_usize(), 0, pt_start_gpa, pt_limit_gpa);

        // 1. Direct physical map of all 64 MiB RAM at `0xffff_8000_0000_0000` (32 × 2 MiB huge PDEs).
        for m in 0..32u64 {
            let gpa = m * (2 * 1024 * 1024);
            pt.map_2m_supervisor(
                K2B_DIRECT_MAP_BASE + gpa,
                gpa,
                PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED | PTE_DIRTY | PTE_NX,
            );
        }
        // 2. Freestanding Ring-0 kernel text at `0xffff_ffff_8020_0000` (1 × 2 MiB executable supervisor PDE).
        pt.map_2m_supervisor(
            K2B_KERNEL_VA,
            K2B_KERNEL_GPA,
            PTE_PRESENT | PTE_WRITABLE | PTE_ACCESSED | PTE_DIRTY,
        );

        // 3. Load freestanding `scoreboard_guest` ELF64 into guest user space.
        let (entry_rip, initial_rsp, slab_after_load) = load_elf_into_arena(
            elf,
            argv,
            ram.base_usize(),
            0,
            slab_start_gpa,
            slab_limit_gpa,
            &mut pt,
        );
        if pretouch_slab {
            let touch_end = (slab_after_load + 8 * 1024 * 1024).min(slab_limit_gpa);
            let mut off = slab_after_load;
            while off < touch_end {
                // SAFETY: Within owned 64 MiB RAM.
                unsafe {
                    core::ptr::write_volatile((ram.base_usize() + off as usize) as *mut u8, 0);
                }
                off += PAGE_U64;
            }
        }

        let st_ptr = (ram.base_usize() + K2B_SHARED_GPA as usize) as *mut K2bShared;
        // Fresh KVM vCPUs initialize guest TSC near 0 (not host TSC); use base_tsc = 0.
        let base_tsc = 0u64;
        // SAFETY: Valid page-aligned struct inside owned RAM.
        unsafe {
            (*st_ptr).ring0_rsp = rsp0_va;
            (*st_ptr).saved_user_rsp = 0;
            (*st_ptr).state_va = state_va;
            (*st_ptr).pml4_gpa = pt.pml4_gpa;
            (*st_ptr).pt_alloc_gpa = pt.next_pt_gpa;
            (*st_ptr).pt_limit_gpa = pt_limit_gpa;
            (*st_ptr).slab_next_gpa = slab_after_load;
            (*st_ptr).slab_limit_gpa = slab_limit_gpa;
            (*st_ptr).next_mmap_va = K2_GUEST_MMAP_BASE;
            (*st_ptr).guest_pid = 4242;
            (*st_ptr).tsc_mult = tsc_mult;
            (*st_ptr).base_tsc = base_tsc;
            (*st_ptr).base_ns = 1_000_000_000;
            (*st_ptr).syscall_ring0_count = 0;
            (*st_ptr).pf_ring0_count = 0;
            (*st_ptr).ring_io_count = 0;
            (*st_ptr).exit_code = 0;
            (*st_ptr).vma_count = 0;
        }

        setup_vcpu_long_mode(
            vcpu_fd.as_raw_fd(),
            pt.pml4_gpa,
            gdt_va,
            idt_va,
            tss_va,
            K2B_KERNEL_VA,
            state_va,
            entry_rip,
            initial_rsp,
        )?;

        // Spawn dedicated Host I/O poller thread serving `K2bIoRing` with ZERO VMEXITs!
        let ring_addr = ram.base_usize() + K2B_IO_RING_GPA as usize;
        let devnull_dup = devnull
            .try_clone()
            .map_err(|e| format!("dup /dev/null: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let poller_handle = std::thread::Builder::new()
            .name("k2b-host-io".into())
            .spawn(move || {
                let mut stdout = Vec::new();
                let ring = ring_addr as *mut K2bIoRing;
                let mut seen = 0u64;
                while !stop_bg.load(Ordering::Acquire) {
                    // SAFETY: `ram` outlives this thread because `IoPollerGuard` joins before `ram` drops.
                    let sq = unsafe { (*ring).sq_tail.load(Ordering::Acquire) };
                    if sq != seen {
                        // SAFETY: Producer published descriptor before Release store to `sq_tail`.
                        unsafe {
                            let op = core::ptr::read_volatile(core::ptr::addr_of!((*ring).op));
                            let fd = core::ptr::read_volatile(core::ptr::addr_of!((*ring).fd));
                            let len = (core::ptr::read_volatile(core::ptr::addr_of!((*ring).len))
                                as usize)
                                .min(3840);
                            let data_ptr = core::ptr::addr_of!((*ring).data).cast::<u8>();
                            let ret: i64 = if op == 1 {
                                if fd == 1 {
                                    for k in 0..len {
                                        stdout.push(core::ptr::read_volatile(data_ptr.add(k)));
                                    }
                                    len as i64
                                } else if fd == 2 {
                                    write(devnull_dup.as_raw_fd(), data_ptr.cast::<c_void>(), len)
                                        as i64
                                } else {
                                    -9
                                }
                            } else {
                                -38
                            };
                            core::ptr::write_volatile(core::ptr::addr_of_mut!((*ring).ret), ret);
                            seen = sq;
                            (*ring).cq_head.store(seen, Ordering::Release);
                        }
                    } else {
                        core::hint::spin_loop();
                    }
                }
                stdout
            })
            .map_err(|e| format!("spawn k2b-host-io thread: {e}"))?;
        let poller = IoPollerGuard {
            stop,
            handle: Some(poller_handle),
        };

        let mut vmexits = 0u64;
        let run_base = run_map.base_usize();
        let wall_start = Instant::now();

        let res = loop {
            if let Err(e) = ioctl_val(vcpu_fd.as_raw_fd(), KVM_RUN, 0) {
                break Err(format!("K2(b) KVM_RUN failed: {e}"));
            }
            // SAFETY: Valid `kvm_run` offset.
            let reason = unsafe { *((run_base + KVM_RUN_OFF_EXIT_REASON) as *const u32) };
            match reason {
                KVM_EXIT_INTR => continue,
                KVM_EXIT_IO => {
                    vmexits += 1;
                    // SAFETY: Valid `kvm_run.io.port` offset.
                    let port = unsafe { *((run_base + KVM_RUN_OFF_IO_PORT) as *const u16) };
                    match port {
                        PORT_EXIT => {
                            // SAFETY: Reading exit status & Ring-0 counters.
                            let (exit_code, sc, pf, rio) = unsafe {
                                (
                                    core::ptr::read_volatile(&(*st_ptr).exit_code),
                                    core::ptr::read_volatile(&(*st_ptr).syscall_ring0_count),
                                    core::ptr::read_volatile(&(*st_ptr).pf_ring0_count),
                                    core::ptr::read_volatile(&(*st_ptr).ring_io_count),
                                )
                            };
                            if exit_code != 0 {
                                break Err(format!("K2(b) guest exited with code {exit_code}"));
                            }
                            break Ok((sc, pf, rio));
                        }
                        PORT_ERR => {
                            // SAFETY: Diagnostic read.
                            let (fva, ferr) = unsafe {
                                (
                                    core::ptr::read_volatile(&(*st_ptr).fault_error_va),
                                    core::ptr::read_volatile(&(*st_ptr).fault_error_code),
                                )
                            };
                            break Err(format!(
                                "K2(b) Ring-0 unhandled exception/fault: va=0x{fva:x} err=0x{ferr:x}"
                            ));
                        }
                        other => break Err(format!("K2(b) unexpected IO port 0x{other:x}")),
                    }
                }
                other => break Err(format!("K2(b) unexpected KVM_EXIT reason {other}")),
            }
        };

        let host_wall_ns = wall_start.elapsed().as_nanos() as u64;
        // Always join poller thread BEFORE `ram` drops!
        let stdout = poller.stop_and_collect();
        let (sc, pf, rio) = res?;
        Ok(K2RunResult {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            vmexits,
            ring0_syscalls: sc,
            ring0_pfs: pf,
            ring_ios: rio,
            host_wall_ns,
        })
    }

    // -----------------------------------------------------------------------
    // K1 Baseline: existing `rvisor_kernel_platform::KvmPlatform` (warden on host)
    // -----------------------------------------------------------------------

    struct K1Vma {
        start: u64,
        len: u64,
        prot: Prot,
        region: HostRegion,
    }

    fn k1_guest_slice(vmas: &[K1Vma], addr: u64, len: usize) -> Option<&[u8]> {
        let end = addr.checked_add(len as u64)?;
        for v in vmas {
            let v_end = v.start.checked_add(v.len)?;
            if v.prot.contains(Prot::READ) && addr >= v.start && end <= v_end {
                let off = (addr - v.start) as usize;
                // SAFETY: Valid host region owned by `v`.
                return Some(unsafe {
                    core::slice::from_raw_parts((v.region.base + off) as *const u8, len)
                });
            }
        }
        None
    }

    fn k1_guest_slice_mut(vmas: &mut [K1Vma], addr: u64, len: usize) -> Option<&mut [u8]> {
        let end = addr.checked_add(len as u64)?;
        for v in vmas.iter_mut() {
            let v_end = v.start.checked_add(v.len)?;
            if v.prot.contains(Prot::WRITE) && addr >= v.start && end <= v_end {
                let off = (addr - v.start) as usize;
                // SAFETY: Valid writable host region owned by `v`.
                return Some(unsafe {
                    core::slice::from_raw_parts_mut((v.region.base + off) as *mut u8, len)
                });
            }
        }
        None
    }

    fn run_k1_guest(
        host: &LinuxHost,
        platform: &KvmPlatform,
        elf: &[u8],
        argv: &[&str],
        devnull: &File,
    ) -> Result<K2RunResult, String> {
        let space = platform
            .new_address_space()
            .map_err(|e| format!("K1 new_address_space: {e:?}"))?;
        let vcpu = VcpuId(1);
        if let Err(e) = platform.new_vcpu(&VcpuConfig {
            id: vcpu,
            cpu_features: CpuFeatures::default(),
        }) {
            let _ = platform.destroy_address_space(space);
            return Err(format!("K1 new_vcpu: {e:?}"));
        }

        struct K1Guard<'a> {
            host: &'a LinuxHost,
            platform: &'a KvmPlatform,
            space: SpaceId,
            vcpu: VcpuId,
            vmas: Vec<K1Vma>,
        }
        impl Drop for K1Guard<'_> {
            fn drop(&mut self) {
                let _ = self.platform.destroy_vcpu(self.vcpu);
                let _ = self.platform.destroy_address_space(self.space);
                for v in self.vmas.drain(..) {
                    let _ = self.host.release_region(v.region.id);
                }
            }
        }

        let mut guard = K1Guard {
            host,
            platform,
            space,
            vcpu,
            vmas: Vec::new(),
        };

        let entry = read_u64_le(elf, 24);
        let phoff = read_u64_le(elf, 32) as usize;
        let phentsize = read_u16_le(elf, 54) as usize;
        let phnum = read_u16_le(elf, 56) as usize;

        for i in 0..phnum {
            let off = phoff + i * phentsize;
            if read_u32_le(elf, off) != PT_LOAD {
                continue;
            }
            let p_flags = read_u32_le(elf, off + 4);
            let p_offset = read_u64_le(elf, off + 8) as usize;
            let p_vaddr = read_u64_le(elf, off + 16);
            let p_filesz = read_u64_le(elf, off + 32) as usize;
            let p_memsz = read_u64_le(elf, off + 40) as usize;
            if p_memsz == 0 {
                continue;
            }
            let va_start = p_vaddr & !0xfff;
            let page_off = (p_vaddr - va_start) as usize;
            let map_len = (page_off + p_memsz + PAGE - 1) & !(PAGE - 1);
            let region = host
                .alloc_backing(map_len)
                .map_err(|e| format!("K1 alloc_backing: {e:?}"))?;
            // SAFETY: Valid host region.
            unsafe {
                let dst = region.base as *mut u8;
                core::ptr::write_bytes(dst, 0, map_len);
                if p_filesz > 0 {
                    core::ptr::copy_nonoverlapping(
                        elf.as_ptr().add(p_offset),
                        dst.add(page_off),
                        p_filesz,
                    );
                }
            }
            let mut prot = Prot::NONE;
            if (p_flags & PF_R) != 0 {
                prot = prot.union(Prot::READ);
            }
            if (p_flags & PF_W) != 0 {
                prot = prot.union(Prot::WRITE);
            }
            if (p_flags & PF_X) != 0 {
                prot = prot.union(Prot::EXEC);
            }
            let run = ExtentRun {
                region: region.id,
                offset: 0,
                len: map_len as u64,
            };
            platform
                .map(
                    space,
                    GuestRange::new(va_start, map_len as u64),
                    MapSource::Extents(run),
                    prot,
                )
                .map_err(|e| format!("K1 map ELF: {e:?}"))?;
            guard.vmas.push(K1Vma {
                start: va_start,
                len: map_len as u64,
                prot,
                region,
            });
        }

        // Stack
        let stack_len = (K2_GUEST_STACK_PAGES * PAGE_U64) as usize;
        let stack_base = K2_GUEST_STACK_TOP - stack_len as u64;
        let stack_reg = host
            .alloc_backing(stack_len)
            .map_err(|e| format!("K1 stack alloc: {e:?}"))?;
        // SAFETY: Valid host region.
        let stack_ptr = stack_reg.base as *mut u8;
        unsafe {
            core::ptr::write_bytes(stack_ptr, 0, stack_len);
        }
        let mut cursor = stack_len;
        let mut str_vas = Vec::with_capacity(argv.len());
        for arg in argv.iter().rev() {
            let bytes = arg.as_bytes();
            cursor -= bytes.len() + 1;
            // SAFETY: Within stack_reg.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), stack_ptr.add(cursor), bytes.len());
                *stack_ptr.add(cursor + bytes.len()) = 0;
            }
            str_vas.push(stack_base + cursor as u64);
        }
        str_vas.reverse();
        cursor &= !0xf;
        let words = 1 + argv.len() + 1 + 1 + 2;
        if !(words * 8).is_multiple_of(16) {
            cursor -= 8;
        }
        let mut frame = Vec::with_capacity(words);
        frame.push(argv.len() as u64);
        frame.extend_from_slice(&str_vas);
        frame.push(0);
        frame.push(0);
        frame.push(0);
        frame.push(0);
        cursor -= frame.len() * 8;
        for (i, &w) in frame.iter().enumerate() {
            // SAFETY: Within stack_reg.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    w.to_le_bytes().as_ptr(),
                    stack_ptr.add(cursor + i * 8),
                    8,
                );
            }
        }
        let sp = stack_base + cursor as u64;
        let srun = ExtentRun {
            region: stack_reg.id,
            offset: 0,
            len: stack_len as u64,
        };
        platform
            .map(
                space,
                GuestRange::new(stack_base, stack_len as u64),
                MapSource::Extents(srun),
                Prot::READ.union(Prot::WRITE),
            )
            .map_err(|e| format!("K1 map stack: {e:?}"))?;
        guard.vmas.push(K1Vma {
            start: stack_base,
            len: stack_len as u64,
            prot: Prot::READ.union(Prot::WRITE),
            region: stack_reg,
        });

        let mut regs = X86_64::init_user_regs(entry, sp);
        let mut next_mmap_va = K2_GUEST_MMAP_BASE;
        let mut stdout = Vec::new();
        let mut vmexits = 0u64;

        loop {
            let exit = platform
                .run(vcpu, space, &mut regs)
                .map_err(|e| format!("K1 platform.run: {e:?}"))?;
            match exit {
                Exit::Kicked => continue,
                Exit::Syscall => {
                    vmexits += 1;
                    let nr = regs.orig_rax;
                    match nr {
                        SYS_GETPID => regs.rax = 4242,
                        SYS_CLOCK_GETTIME => {
                            let ns = host.monotonic_nanos();
                            let ts_addr = regs.rsi;
                            let Some(dst) = k1_guest_slice_mut(&mut guard.vmas, ts_addr, 16) else {
                                regs.rax = (-14i64) as u64;
                                continue;
                            };
                            dst[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
                            dst[8..16]
                                .copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
                            regs.rax = 0;
                        }
                        SYS_WRITE => {
                            let fd = regs.rdi;
                            let buf = regs.rsi;
                            let len = regs.rdx as usize;
                            let Some(src) = k1_guest_slice(&guard.vmas, buf, len) else {
                                regs.rax = (-14i64) as u64;
                                continue;
                            };
                            if fd == 1 {
                                stdout.extend_from_slice(src);
                                regs.rax = len as u64;
                            } else if fd == 2 {
                                // SAFETY: Valid /dev/null fd and buffer slice.
                                let n = unsafe {
                                    write(devnull.as_raw_fd(), src.as_ptr().cast::<c_void>(), len)
                                };
                                regs.rax = n as u64;
                            } else {
                                regs.rax = (-9i64) as u64;
                            }
                        }
                        SYS_MMAP => {
                            let len = regs.rsi;
                            let aligned = (len + PAGE_U64 - 1) & !(PAGE_U64 - 1);
                            let prot_bits = regs.rdx;
                            let mut prot = Prot::NONE;
                            if (prot_bits & 1) != 0 {
                                prot = prot.union(Prot::READ);
                            }
                            if (prot_bits & 2) != 0 {
                                prot = prot.union(Prot::WRITE);
                            }
                            if (prot_bits & 4) != 0 {
                                prot = prot.union(Prot::EXEC);
                            }
                            let va = next_mmap_va;
                            next_mmap_va += aligned;
                            let region = host
                                .alloc_backing(aligned as usize)
                                .map_err(|e| format!("K1 mmap alloc: {e:?}"))?;
                            guard.vmas.push(K1Vma {
                                start: va,
                                len: aligned,
                                prot,
                                region,
                            });
                            regs.rax = va;
                        }
                        SYS_MUNMAP => {
                            let addr = regs.rdi;
                            let len = (regs.rsi + PAGE_U64 - 1) & !(PAGE_U64 - 1);
                            let _ = platform.unmap(space, GuestRange::new(addr, len));
                            if let Some(pos) = guard
                                .vmas
                                .iter()
                                .position(|v| v.start == addr && v.len == len)
                            {
                                let v = guard.vmas.remove(pos);
                                let _ = host.release_region(v.region.id);
                            }
                            regs.rax = 0;
                        }
                        SYS_EXIT_GROUP => {
                            if regs.rdi != 0 {
                                return Err(format!("K1 guest exited {}", regs.rdi));
                            }
                            return Ok(K2RunResult {
                                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                                vmexits,
                                ring0_syscalls: 0,
                                ring0_pfs: 0,
                                ring_ios: 0,
                                host_wall_ns: 0,
                            });
                        }
                        other => return Err(format!("K1 unexpected syscall {other}")),
                    }
                }
                Exit::Fault { addr, access } => {
                    vmexits += 1;
                    let page_va = addr & !0xfff;
                    let mut resolved = false;
                    for v in &guard.vmas {
                        if page_va >= v.start && page_va < v.start + v.len {
                            let need_w = access == Access::WRITE;
                            if need_w && !v.prot.contains(Prot::WRITE) {
                                return Err(format!("K1 write fault on RO page 0x{addr:x}"));
                            }
                            let run = ExtentRun {
                                region: v.region.id,
                                offset: page_va - v.start,
                                len: PAGE_U64,
                            };
                            platform
                                .map(
                                    space,
                                    GuestRange::new(page_va, PAGE_U64),
                                    MapSource::Extents(run),
                                    v.prot,
                                )
                                .map_err(|e| format!("K1 demand map: {e:?}"))?;
                            resolved = true;
                            break;
                        }
                    }
                    if !resolved {
                        return Err(format!("K1 unmapped fault at 0x{addr:x}"));
                    }
                }
                other => return Err(format!("K1 unexpected exit: {other:?}")),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Orchestrator & Report
    // -----------------------------------------------------------------------

    struct RowResult {
        label: String,
        syscall_ns: Result<f64, String>,
        pagefault_us: Result<f64, String>,
        writeio_ns: Result<f64, String>,
        vmexits_syscall: Option<u64>,
        vmexits_pf: Option<u64>,
        vmexits_io: Option<u64>,
        note: String,
    }

    fn fmt_ns(r: &Result<f64, String>) -> String {
        match r {
            Ok(v) => format!("{v:.1} ns"),
            Err(e) => format!("n/a ({e})"),
        }
    }

    fn fmt_us(r: &Result<f64, String>) -> String {
        match r {
            Ok(v) => format!("{v:.2} us"),
            Err(e) => format!("n/a ({e})"),
        }
    }

    fn fmt_exits(o: Option<u64>) -> String {
        o.map(|n| n.to_string()).unwrap_or_else(|| "-".into())
    }

    fn host_is_virtualized() -> bool {
        let ecx: u32;
        // SAFETY: Standard CPUID leaf 1; preserves `rbx`.
        unsafe {
            let mut out_ecx: u32;
            asm!(
                "push rbx",
                "mov eax, 1",
                "cpuid",
                "mov {ecx_out:e}, ecx",
                "pop rbx",
                ecx_out = out(reg) out_ecx,
                out("eax") _,
                out("ecx") _,
                out("edx") _,
            );
            ecx = out_ecx;
        }
        ((ecx >> 31) & 1) != 0
    }

    pub fn run() {
        let tmp = TempDir::new("bench");
        let guest_bin = compile_scoreboard_guest(&tmp.0);
        let guest_elf = fs::read(&guest_bin).expect("read scoreboard_guest");
        let k2b_kernel_bin = compile_k2b_kernel(&tmp.0);
        let devnull = open_dev_null();
        let kvm_env = if host_is_virtualized() {
            "nested KVM"
        } else {
            "bare-metal KVM"
        };

        let sy_arg = SYSCALL_ITERS.to_string();
        let pf_arg = PAGEFAULT_PAGES.to_string();
        let io_arg = WRITEIO_ITERS.to_string();

        let runsc_info = detect_runsc();
        let mut rows: Vec<RowResult> = Vec::new();

        // 1. Native Linux
        {
            let sy = run_cmd_bounded(Command::new(&guest_bin).args(["syscall", &sy_arg]), false)
                .and_then(|s| parse_kv_f64(&s, "syscall_ns"));
            let pf = run_cmd_bounded(Command::new(&guest_bin).args(["pagefault", &pf_arg]), false)
                .and_then(|s| parse_kv_f64(&s, "page_fault_us"));
            let io = run_cmd_bounded(Command::new(&guest_bin).args(["writeio", &io_arg]), true)
                .and_then(|s| parse_kv_f64(&s, "writeio_ns"));
            rows.push(RowResult {
                label: "native Linux".into(),
                syscall_ns: sy,
                pagefault_us: pf,
                writeio_ns: io,
                note: "host kernel directly".into(),
                vmexits_syscall: None,
                vmexits_pf: None,
                vmexits_io: None,
            });
        }

        // 2. gVisor `runsc` (`--platform=kvm` and `--platform=systrap`)
        if let Some((ref runsc_path, ref runsc_ver)) = runsc_info {
            let kvm_note = format!("gVisor Ring-0 Sentry ({kvm_env})");
            for (plat, note) in [
                ("kvm", kvm_note.as_str()),
                ("systrap", "gVisor systrap (non-KVM comparator)"),
            ] {
                let run_one = |mode: &str, arg: &str, discard_err: bool| {
                    let root = TempDir::new(&format!("runsc-{plat}-{mode}"));
                    run_cmd_bounded(
                        Command::new(runsc_path).args([
                            &format!("--root={}", root.0.display()),
                            &format!("--platform={plat}"),
                            "--network=none",
                            "--rootless",
                            "do",
                            guest_bin.to_str().unwrap(),
                            mode,
                            arg,
                        ]),
                        discard_err,
                    )
                };
                let sy =
                    run_one("syscall", &sy_arg, false).and_then(|s| parse_kv_f64(&s, "syscall_ns"));
                let pf = run_one("pagefault", &pf_arg, false)
                    .and_then(|s| parse_kv_f64(&s, "page_fault_us"));
                let io =
                    run_one("writeio", &io_arg, true).and_then(|s| parse_kv_f64(&s, "writeio_ns"));
                rows.push(RowResult {
                    label: format!("runsc --platform={plat}"),
                    syscall_ns: sy,
                    pagefault_us: pf,
                    writeio_ns: io,
                    note: format!("{note}; {runsc_ver}"),
                    vmexits_syscall: None,
                    vmexits_pf: None,
                    vmexits_io: None,
                });
            }
        } else {
            rows.push(RowResult {
                label: "runsc".into(),
                syscall_ns: Err("runsc binary not installed".into()),
                pagefault_us: Err("runsc binary not installed".into()),
                writeio_ns: Err("runsc binary not installed".into()),
                note: "missing comparator".into(),
                vmexits_syscall: None,
                vmexits_pf: None,
                vmexits_io: None,
            });
        }

        // 3. rvisor K1 (`KvmPlatform`, warden on host)
        {
            let host = LinuxHost::new();
            match KvmPlatform::with_registry(host.registry()) {
                Ok(kvm) => {
                    let sy = run_k1_guest(
                        &host,
                        &kvm,
                        &guest_elf,
                        &["guest", "syscall", &sy_arg],
                        &devnull,
                    );
                    let pf = run_k1_guest(
                        &host,
                        &kvm,
                        &guest_elf,
                        &["guest", "pagefault", &pf_arg],
                        &devnull,
                    );
                    let io = run_k1_guest(
                        &host,
                        &kvm,
                        &guest_elf,
                        &["guest", "writeio", &io_arg],
                        &devnull,
                    );
                    rows.push(RowResult {
                        label: "rvisor K1 (KvmPlatform, host warden)".into(),
                        vmexits_syscall: sy.as_ref().ok().map(|r| r.vmexits),
                        vmexits_pf: pf.as_ref().ok().map(|r| r.vmexits),
                        vmexits_io: io.as_ref().ok().map(|r| r.vmexits),
                        syscall_ns: sy.and_then(|r| parse_kv_f64(&r.stdout, "syscall_ns")),
                        pagefault_us: pf.and_then(|r| parse_kv_f64(&r.stdout, "page_fault_us")),
                        writeio_ns: io.and_then(|r| parse_kv_f64(&r.stdout, "writeio_ns")),
                        note: format!("{kvm_env}; 1 VMEXIT per syscall, #PF, and write"),
                    });
                }
                Err(PlatformError::Unsupported) => {
                    rows.push(RowResult {
                        label: "rvisor K1 (KvmPlatform)".into(),
                        syscall_ns: Err("/dev/kvm unavailable".into()),
                        pagefault_us: Err("/dev/kvm unavailable".into()),
                        writeio_ns: Err("/dev/kvm unavailable".into()),
                        note: "skipped".into(),
                        vmexits_syscall: None,
                        vmexits_pf: None,
                        vmexits_io: None,
                    });
                }
                Err(e) => panic!("KvmPlatform::with_registry unexpected error: {e:?}"),
            }
        }

        // 4. rvisor K2(a) (hosted Rust in KVM guest Ring 0, bluepill host VMEXIT on write)
        {
            let sy = run_k2a_guest(&guest_elf, &["guest", "syscall", &sy_arg], &devnull, false);
            let pf = run_k2a_guest(
                &guest_elf,
                &["guest", "pagefault", &pf_arg],
                &devnull,
                false,
            );
            let pf_warm =
                run_k2a_guest(&guest_elf, &["guest", "pagefault", &pf_arg], &devnull, true);
            let io = run_k2a_guest(&guest_elf, &["guest", "writeio", &io_arg], &devnull, false);
            let wall_check =
                run_k2a_guest(&guest_elf, &["guest", "syscall", "500000"], &devnull, false);
            let warm_pf_str = pf_warm
                .as_ref()
                .ok()
                .and_then(|r| parse_kv_f64(&r.stdout, "page_fault_us").ok())
                .map(|v| format!("{v:.2}us"))
                .unwrap_or_else(|| "err".into());
            let wall_str = wall_check
                .as_ref()
                .ok()
                .and_then(|r| {
                    parse_kv_f64(&r.stdout, "total_ns").ok().map(|g| {
                        format!(
                            "500k-wall={:.2}ms/guest={:.2}ms",
                            r.host_wall_ns as f64 / 1e6,
                            g / 1e6
                        )
                    })
                })
                .unwrap_or_else(|| "wall-err".into());
            let detail = match (&sy, &pf, &io) {
                (Ok(rs), Ok(rp), Ok(ri)) => format!(
                    "{kvm_env}; Ring-0 Rust (+XMM save) syscalls={}/{}/{}, #PFs={} (warm-slab #PF={}), {}",
                    rs.ring0_syscalls,
                    rp.ring0_syscalls,
                    ri.ring0_syscalls,
                    rp.ring0_pfs,
                    warm_pf_str,
                    wall_str
                ),
                _ => format!("{kvm_env}; hosted Rust in Ring 0"),
            };
            rows.push(RowResult {
                label: "rvisor K2(a) (hosted Rust Ring-0, bluepill)".into(),
                vmexits_syscall: sy.as_ref().ok().map(|r| r.vmexits),
                vmexits_pf: pf.as_ref().ok().map(|r| r.vmexits),
                vmexits_io: io.as_ref().ok().map(|r| r.vmexits),
                syscall_ns: sy.and_then(|r| parse_kv_f64(&r.stdout, "syscall_ns")),
                pagefault_us: pf.and_then(|r| parse_kv_f64(&r.stdout, "page_fault_us")),
                writeio_ns: io.and_then(|r| parse_kv_f64(&r.stdout, "writeio_ns")),
                note: detail,
            });
        }

        // 5. rvisor K2(b) (freestanding Ring-0 kernel + lock-free shared-memory Host I/O Ring)
        {
            let sy = run_k2b_guest(
                &guest_elf,
                &["guest", "syscall", &sy_arg],
                &k2b_kernel_bin,
                &devnull,
                false,
            );
            let pf = run_k2b_guest(
                &guest_elf,
                &["guest", "pagefault", &pf_arg],
                &k2b_kernel_bin,
                &devnull,
                false,
            );
            let pf_warm = run_k2b_guest(
                &guest_elf,
                &["guest", "pagefault", &pf_arg],
                &k2b_kernel_bin,
                &devnull,
                true,
            );
            let io = run_k2b_guest(
                &guest_elf,
                &["guest", "writeio", &io_arg],
                &k2b_kernel_bin,
                &devnull,
                false,
            );
            let wall_check = run_k2b_guest(
                &guest_elf,
                &["guest", "syscall", "500000"],
                &k2b_kernel_bin,
                &devnull,
                false,
            );
            let warm_pf_str = pf_warm
                .as_ref()
                .ok()
                .and_then(|r| parse_kv_f64(&r.stdout, "page_fault_us").ok())
                .map(|v| format!("{v:.2}us"))
                .unwrap_or_else(|| "err".into());
            let wall_str = wall_check
                .as_ref()
                .ok()
                .and_then(|r| {
                    parse_kv_f64(&r.stdout, "total_ns").ok().map(|g| {
                        format!(
                            "500k-wall={:.2}ms/guest={:.2}ms",
                            r.host_wall_ns as f64 / 1e6,
                            g / 1e6
                        )
                    })
                })
                .unwrap_or_else(|| "wall-err".into());
            let detail = match (&sy, &pf, &io) {
                (Ok(rs), Ok(rp), Ok(ri)) => format!(
                    "{kvm_env}; Ring-0 (-mno-sse) syscalls={}/{}/{}, #PFs={} (warm-slab #PF={}), ring-IOs={}, k2b={}B, {}",
                    rs.ring0_syscalls,
                    rp.ring0_syscalls,
                    ri.ring0_syscalls,
                    rp.ring0_pfs,
                    warm_pf_str,
                    ri.ring_ios,
                    k2b_kernel_bin.len(),
                    wall_str
                ),
                _ => format!("{kvm_env}; freestanding Ring-0 + shm I/O ring"),
            };
            rows.push(RowResult {
                label: "rvisor K2(b) (freestanding Ring-0 + shm ring)".into(),
                vmexits_syscall: sy.as_ref().ok().map(|r| r.vmexits),
                vmexits_pf: pf.as_ref().ok().map(|r| r.vmexits),
                vmexits_io: io.as_ref().ok().map(|r| r.vmexits),
                syscall_ns: sy.and_then(|r| parse_kv_f64(&r.stdout, "syscall_ns")),
                pagefault_us: pf.and_then(|r| parse_kv_f64(&r.stdout, "page_fault_us")),
                writeio_ns: io.and_then(|r| parse_kv_f64(&r.stdout, "writeio_ns")),
                note: detail,
            });
        }

        println!(
            "=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ==="
        );
        println!(
            "guest: freestanding scoreboard_guest.c ({} B) | syscall_iters={} | pagefault_pages={} | writeio_iters={}",
            guest_elf.len(),
            SYSCALL_ITERS,
            PAGEFAULT_PAGES,
            WRITEIO_ITERS
        );
        if let Some((_, ref ver)) = runsc_info {
            println!("runsc: {ver}");
        }
        println!(
            "NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized)."
        );
        println!();
        println!(
            "| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |"
        );
        println!("|---|---:|---:|---:|---:|---|");
        for r in &rows {
            println!(
                "| {} | {} | {} | {} | {} / {} / {} | {} |",
                r.label,
                fmt_ns(&r.syscall_ns),
                fmt_us(&r.pagefault_us),
                fmt_ns(&r.writeio_ns),
                fmt_exits(r.vmexits_syscall),
                fmt_exits(r.vmexits_pf),
                fmt_exits(r.vmexits_io),
                r.note,
            );
        }
    }
}
