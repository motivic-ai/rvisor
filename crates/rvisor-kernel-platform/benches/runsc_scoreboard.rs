//! Three-column Linux guest syscall & page-fault scoreboard (x86-64 and arm64):
//!   `native Linux` | `runsc` (gVisor) | `rvisor` (`Platform` backends)
//!
//! Compiles `benches/guests/scoreboard_guest.c` once into an isolated temporary
//! directory (`-O2 -static -nostdlib -no-pie -fno-stack-protector`, freestanding
//! ELF64 using only `write`, `mmap`, `munmap`, `getpid`, `clock_gettime`,
//! `exit_group`) and executes that exact same static ELF64 binary in one run on
//! the same host, for its `syscall`, `pagefault` and `writeio` workloads, across:
//! 1. **Native Linux** (host kernel directly)
//! 2. **`runsc`** (`--platform=systrap`, `--platform=kvm`, `--platform=ptrace`),
//!    recording the exact `runsc --version` and leaving any unavailable cell
//!    empty with the exact reason.
//! 3. **`rvisor`** (all platform backends available on this host architecture) via
//!    a minimal 6-syscall ELF64 loader + lazy/eager anonymous MM shim (distinct
//!    from full `rvisor-warden`, labeled explicitly in output).
//!
//! The guest's `noop` start-up workload is not timed here: the shim skips ELF
//! loading and process set-up, so `cargo xtask bench runtime` (full warden) owns it.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("runsc_scoreboard benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    linux_scoreboard::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_scoreboard {
    use std::collections::HashSet;
    use std::fs;
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::{Arch, Regs};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{
        LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

    #[cfg(target_arch = "x86_64")]
    mod arch_ops {
        use super::*;
        use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};

        pub const ARCH_LABEL: &str = "x86-64";
        pub const SYS_WRITE: u64 = 1;
        pub const SYS_MMAP: u64 = 9;
        pub const SYS_MUNMAP: u64 = 11;
        pub const SYS_GETPID: u64 = 39;
        pub const SYS_CLOCK_GETTIME: u64 = 228;
        pub const SYS_EXIT_GROUP: u64 = 231;

        pub fn default_cpu_features() -> CpuFeatures {
            CpuFeatures::default()
        }

        pub fn init_user_regs(entry: u64, sp: u64) -> Regs {
            X86_64::init_user_regs(entry, sp)
        }

        pub fn syscall_nr(regs: &Regs) -> u64 {
            regs.orig_rax
        }

        pub fn arg0(regs: &Regs) -> u64 {
            regs.rdi
        }

        pub fn arg1(regs: &Regs) -> u64 {
            regs.rsi
        }

        pub fn arg2(regs: &Regs) -> u64 {
            regs.rdx
        }

        pub fn set_ret(regs: &mut Regs, val: u64) {
            regs.rax = val;
        }

        pub fn pc(regs: &Regs) -> u64 {
            regs.rip
        }
    }

    #[cfg(target_arch = "aarch64")]
    mod arch_ops {
        use super::*;
        use rvisor_kernel_arch::arm64::{Arm64, CpuFeatures};

        pub const ARCH_LABEL: &str = "arm64";
        pub const SYS_WRITE: u64 = 64;
        pub const SYS_MMAP: u64 = 222;
        pub const SYS_MUNMAP: u64 = 215;
        pub const SYS_GETPID: u64 = 172;
        pub const SYS_CLOCK_GETTIME: u64 = 113;
        pub const SYS_EXIT_GROUP: u64 = 94;

        pub fn default_cpu_features() -> CpuFeatures {
            CpuFeatures::default()
        }

        pub fn init_user_regs(entry: u64, sp: u64) -> Regs {
            Arm64::init_user_regs(entry, sp)
        }

        pub fn syscall_nr(regs: &Regs) -> u64 {
            regs.pt.x[8]
        }

        pub fn arg0(regs: &Regs) -> u64 {
            regs.pt.x[0]
        }

        pub fn arg1(regs: &Regs) -> u64 {
            regs.pt.x[1]
        }

        pub fn arg2(regs: &Regs) -> u64 {
            regs.pt.x[2]
        }

        pub fn set_ret(regs: &mut Regs, val: u64) {
            regs.pt.x[0] = val;
        }

        pub fn pc(regs: &Regs) -> u64 {
            regs.pt.pc
        }
    }

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;

    const PT_LOAD: u32 = 1;
    const PF_X: u32 = 1;
    const PF_W: u32 = 2;
    const PF_R: u32 = 4;

    const SYSCALL_ITERS: u64 = 20_000;
    const PAGEFAULT_PAGES: u64 = 1_024;
    const WRITEIO_ITERS: u64 = 20_000;
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(30);

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-scoreboard-{tag}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create isolated temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(500);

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
        fn wait_with_timeout(mut self, timeout: Duration) -> Result<(i32, String, String), String> {
            let child = self.0.as_mut().expect("child present");
            // Drain stdout and stderr concurrently BEFORE polling `try_wait()` so a child
            // emitting >64 KiB (e.g., compiler diagnostics or a Go stacktrace) never deadlocks
            // on a full pipe buffer, and receive with a bounded grace timeout after exit/kill
            // so a lingering grandchild holding a pipe fd can never hang the runner.
            let out_rx = child.stdout.take().map(spawn_pipe_reader);
            let err_rx = child.stderr.take().map(spawn_pipe_reader);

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
                            let stderr = collect(err_rx);
                            let detail = stderr.trim();
                            return Err(if detail.is_empty() {
                                format!("timed out after {}s", timeout.as_secs())
                            } else {
                                format!("timed out after {}s: {detail}", timeout.as_secs())
                            });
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
            let stdout = collect(out_rx);
            let stderr = collect(err_rx);
            Ok((status.code().unwrap_or(-1), stdout, stderr))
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

    fn run_command_bounded(cmd: &mut Command) -> Result<String, String> {
        run_command_bounded_stderr(cmd, Stdio::piped())
    }

    fn run_command_bounded_stderr(cmd: &mut Command, stderr: Stdio) -> Result<String, String> {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|e| format!("spawn failed: {e}"))?;
        let (code, stdout, stderr) =
            ChildGuard(Some(child)).wait_with_timeout(SUBPROCESS_TIMEOUT)?;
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

    fn compile_guest(dir: &Path) -> PathBuf {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("benches")
            .join("guests")
            .join("scoreboard_guest.c");
        let bin = dir.join("scoreboard_guest");
        let out = run_command_bounded(
            Command::new("cc")
                .arg("-O2")
                .arg("-static")
                .arg("-nostdlib")
                .arg("-no-pie")
                .arg("-fno-stack-protector")
                .arg("-fno-builtin")
                .arg("-o")
                .arg(&bin)
                .arg(&src),
        )
        .expect("compile freestanding scoreboard_guest.c with cc");
        let _ = out;
        bin
    }

    fn detect_runsc() -> Option<(PathBuf, String)> {
        let candidates = [
            PathBuf::from("/usr/local/bin/runsc"),
            PathBuf::from("runsc"),
        ];
        for cand in candidates {
            if let Ok(ver) = run_command_bounded(Command::new(&cand).arg("--version")) {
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
        Err(format!("missing `{key}=` in guest output: {output:?}"))
    }

    // -----------------------------------------------------------------------
    // Minimal 6-syscall + lazy/eager anonymous MM ELF64 guest runner on rvisor Platform
    // -----------------------------------------------------------------------

    #[derive(Copy, Clone, Debug)]
    enum MmapMode {
        LazyDemandFault,
        EagerMap,
    }

    struct Vma {
        start: u64,
        len: u64,
        prot: Prot,
        region: HostRegion,
    }

    fn read_u16_le(bytes: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(bytes[off..off + 2].try_into().expect("u16 slice"))
    }

    fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().expect("u32 slice"))
    }

    fn read_u64_le(bytes: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().expect("u64 slice"))
    }

    fn elf_prot(p_flags: u32) -> Prot {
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
        prot
    }

    fn linux_prot_to_rvisor(bits: u64) -> Prot {
        let mut prot = Prot::NONE;
        if (bits & 1) != 0 {
            prot = prot.union(Prot::READ);
        }
        if (bits & 2) != 0 {
            prot = prot.union(Prot::WRITE);
        }
        if (bits & 4) != 0 {
            prot = prot.union(Prot::EXEC);
        }
        prot
    }

    fn guest_slice(vmas: &[Vma], addr: u64, len: usize) -> Option<&[u8]> {
        let end = addr.checked_add(len as u64)?;
        for v in vmas {
            let v_end = v.start.checked_add(v.len)?;
            if v.prot.contains(Prot::READ) && addr >= v.start && end <= v_end {
                let off = usize::try_from(addr - v.start).ok()?;
                // SAFETY: `v.region.base` owns `v.len` readable bytes mapped in the warden
                // and `off + len <= v.len` is verified above.
                return Some(unsafe {
                    core::slice::from_raw_parts((v.region.base + off) as *const u8, len)
                });
            }
        }
        None
    }

    fn guest_write_bytes(vmas: &[Vma], addr: u64, data: &[u8]) -> bool {
        let Some(end) = addr.checked_add(data.len() as u64) else {
            return false;
        };
        for v in vmas {
            let Some(v_end) = v.start.checked_add(v.len) else {
                continue;
            };
            if v.prot.contains(Prot::WRITE) && addr >= v.start && end <= v_end {
                let Ok(off) = usize::try_from(addr - v.start) else {
                    return false;
                };
                // SAFETY: `v.region.base` owns `v.len` writable bytes mapped in the warden
                // and `off + data.len() <= v.len` is verified above.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        (v.region.base + off) as *mut u8,
                        data.len(),
                    );
                }
                return true;
            }
        }
        false
    }

    /// RAII teardown guard ensuring any early error or panic inside `run_elf_on_platform`
    /// destroys the vCPU, destroys the address space (reaping its stub child process),
    /// and releases every allocated host backing region.
    struct ElfRunGuard<'a> {
        host: &'a LinuxHost,
        platform: &'a dyn Platform,
        space: SpaceId,
        vcpu: Option<VcpuId>,
        vmas: Vec<Vma>,
    }

    impl Drop for ElfRunGuard<'_> {
        fn drop(&mut self) {
            if let Some(vcpu) = self.vcpu.take() {
                let _ = self.platform.destroy_vcpu(vcpu);
            }
            let _ = self.platform.destroy_address_space(self.space);
            for v in self.vmas.drain(..) {
                let _ = self.host.release_region(v.region.id);
            }
        }
    }

    fn run_elf_on_platform(
        host: &LinuxHost,
        platform: &dyn Platform,
        mut devnull: &fs::File,
        vcpu_id: u32,
        elf_bytes: &[u8],
        argv: &[&str],
        mmap_mode: MmapMode,
    ) -> Result<(String, u64), String> {
        if elf_bytes.len() < 64 || &elf_bytes[0..4] != b"\x7fELF" || elf_bytes[4] != 2 {
            return Err("expected ELF64 guest binary".to_string());
        }
        let e_entry = read_u64_le(elf_bytes, 24);
        let e_phoff = usize::try_from(read_u64_le(elf_bytes, 32))
            .map_err(|_| "ELF e_phoff overflows usize".to_string())?;
        let e_phentsize = read_u16_le(elf_bytes, 54) as usize;
        let e_phnum = read_u16_le(elf_bytes, 56) as usize;
        if e_phentsize < 56 {
            return Err(format!("ELF e_phentsize too small: {e_phentsize}"));
        }
        let ph_table_end = e_phnum
            .checked_mul(e_phentsize)
            .and_then(|bytes| e_phoff.checked_add(bytes))
            .ok_or_else(|| "ELF program header table overflows usize".to_string())?;
        if ph_table_end > elf_bytes.len() {
            return Err(format!(
                "ELF program header table exceeds file length ({ph_table_end} > {})",
                elf_bytes.len()
            ));
        }

        let space = platform
            .new_address_space()
            .map_err(|e| format!("new_address_space: {e:?}"))?;
        let mut guard = ElfRunGuard {
            host,
            platform,
            space,
            vcpu: None,
            vmas: Vec::new(),
        };

        // 1. Load all PT_LOAD segments into fresh backings with full checked bounds.
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            let p_type = read_u32_le(elf_bytes, off);
            if p_type != PT_LOAD {
                continue;
            }
            let p_flags = read_u32_le(elf_bytes, off + 4);
            let p_offset = usize::try_from(read_u64_le(elf_bytes, off + 8))
                .map_err(|_| "PT_LOAD p_offset overflows usize".to_string())?;
            let p_vaddr = read_u64_le(elf_bytes, off + 16);
            let p_filesz = usize::try_from(read_u64_le(elf_bytes, off + 32))
                .map_err(|_| "PT_LOAD p_filesz overflows usize".to_string())?;
            let p_memsz = usize::try_from(read_u64_le(elf_bytes, off + 40))
                .map_err(|_| "PT_LOAD p_memsz overflows usize".to_string())?;
            if p_memsz == 0 {
                continue;
            }
            if p_filesz > p_memsz {
                return Err(format!(
                    "PT_LOAD p_filesz ({p_filesz}) exceeds p_memsz ({p_memsz})"
                ));
            }
            let file_end = p_offset
                .checked_add(p_filesz)
                .ok_or_else(|| "PT_LOAD p_offset + p_filesz overflow".to_string())?;
            if file_end > elf_bytes.len() {
                return Err(format!(
                    "PT_LOAD file range {p_offset}..{file_end} exceeds ELF length {}",
                    elf_bytes.len()
                ));
            }
            let seg_start = p_vaddr & !(PAGE_U64 - 1);
            let page_delta = (p_vaddr - seg_start) as usize;
            let seg_span = page_delta
                .checked_add(p_memsz)
                .ok_or_else(|| "PT_LOAD page_delta + p_memsz overflow".to_string())?;
            let seg_len = seg_span
                .div_ceil(PAGE)
                .checked_mul(PAGE)
                .ok_or_else(|| "PT_LOAD seg_len overflow".to_string())?;
            let seg_end = seg_start
                .checked_add(seg_len as u64)
                .ok_or_else(|| "PT_LOAD seg_end overflow".to_string())?;
            if guard
                .vmas
                .iter()
                .any(|v| seg_start < v.start + v.len && seg_end > v.start)
            {
                return Err(format!(
                    "overlapping PT_LOAD page range [{seg_start:#x}, {seg_end:#x})"
                ));
            }

            let reg = host
                .alloc_backing(seg_len)
                .map_err(|e| format!("alloc PT_LOAD backing: {e:?}"))?;
            // Push immediately into `guard.vmas` so even a `platform.map` failure releases `reg`.
            let prot = elf_prot(p_flags);
            let reg_id = reg.id;
            let reg_base = reg.base;
            guard.vmas.push(Vma {
                start: seg_start,
                len: seg_len as u64,
                prot,
                region: reg,
            });
            // SAFETY: `reg_base` owns `seg_len` freshly zeroed writable bytes and we verified
            // `page_delta + p_filesz <= page_delta + p_memsz <= seg_len` and `file_end <= elf_bytes.len()`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    elf_bytes[p_offset..file_end].as_ptr(),
                    (reg_base + page_delta) as *mut u8,
                    p_filesz,
                );
            }
            platform
                .map(
                    space,
                    GuestRange::new(seg_start, seg_len as u64),
                    MapSource::Extents(ExtentRun {
                        region: reg_id,
                        offset: 0,
                        len: seg_len as u64,
                    }),
                    prot,
                )
                .map_err(|e| format!("map PT_LOAD: {e:?}"))?;
        }

        // 2. Map 64 KiB guest stack with Linux initial SysV stack layout (argc, argv[], NULL, NULL, auxv=0).
        let stack_va = 0x0000_0000_7000_0000u64;
        let stack_len = 16 * PAGE;
        let stack_reg = host
            .alloc_backing(stack_len)
            .map_err(|e| format!("alloc stack: {e:?}"))?;
        let stack_id = stack_reg.id;
        let stack_base = stack_reg.base;
        guard.vmas.push(Vma {
            start: stack_va,
            len: stack_len as u64,
            prot: Prot::READ.union(Prot::WRITE),
            region: stack_reg,
        });
        let stack_top = stack_va + stack_len as u64;
        let mut sp = stack_top;

        let mut argv_ptrs = Vec::with_capacity(argv.len());
        for &arg in argv.iter().rev() {
            let bytes = arg.as_bytes();
            let need = (bytes.len() as u64)
                .checked_add(1)
                .ok_or_else(|| "argv string length overflow".to_string())?;
            sp = sp
                .checked_sub(need)
                .filter(|&s| s >= stack_va)
                .ok_or_else(|| "argv strings exceed guest stack size".to_string())?;
            let off = (sp - stack_va) as usize;
            let dst = (stack_base + off) as *mut u8;
            // SAFETY: Verified `stack_va <= sp` and `sp + bytes.len() + 1 <= stack_top`.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                *dst.add(bytes.len()) = 0;
            }
            argv_ptrs.push(sp);
        }
        argv_ptrs.reverse();

        // Align down to 16 bytes, then push [argc, argv[0..], NULL, envp=NULL, AT_NULL=0, 0].
        let words_needed = 1usize
            .checked_add(argv_ptrs.len())
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| "argv table size overflow".to_string())?;
        let frame_bytes = (words_needed as u64)
            .checked_mul(8)
            .ok_or_else(|| "initial stack frame overflow".to_string())?;
        sp &= !15u64;
        sp = sp
            .checked_sub(frame_bytes)
            .map(|s| s & !15u64)
            .filter(|&s| s >= stack_va)
            .ok_or_else(|| "initial SysV stack frame exceeds guest stack size".to_string())?;

        let mut cursor = sp;
        let mut push_u64 = |val: u64| -> Result<(), String> {
            let end = cursor
                .checked_add(8)
                .filter(|&e| e <= stack_top)
                .ok_or_else(|| "initial stack write out of bounds".to_string())?;
            let dst = (stack_base + (cursor - stack_va) as usize) as *mut u64;
            // SAFETY: `cursor` is 8-byte aligned and `[cursor, end)` lies inside `[stack_va, stack_top)`.
            unsafe {
                core::ptr::write_volatile(dst, val);
            }
            cursor = end;
            Ok(())
        };
        push_u64(argv_ptrs.len() as u64)?;
        for ptr in argv_ptrs {
            push_u64(ptr)?;
        }
        push_u64(0)?; // argv terminator
        push_u64(0)?; // envp terminator
        push_u64(0)?; // AT_NULL
        push_u64(0)?;

        platform
            .map(
                space,
                GuestRange::new(stack_va, stack_len as u64),
                MapSource::Extents(ExtentRun {
                    region: stack_id,
                    offset: 0,
                    len: stack_len as u64,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .map_err(|e| format!("map stack: {e:?}"))?;

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: arch_ops::default_cpu_features(),
            })
            .map_err(|e| format!("new_vcpu: {e:?}"))?;
        guard.vcpu = Some(vcpu);

        let mut regs = arch_ops::init_user_regs(e_entry, sp);
        let mut next_mmap_va = 0x0000_0001_0000_0000u64; // 2 MiB-aligned anonymous bump allocator
        let mut stdout_buf = Vec::new();
        let mut fault_count = 0u64;
        let mut demand_mapped_pages: HashSet<u64> = HashSet::new();
        let mut exit_code: Option<i32> = None;

        let run_res: Result<(), String> = loop {
            match platform.run(vcpu, space, &mut regs) {
                Ok(Exit::Syscall) => match arch_ops::syscall_nr(&regs) {
                    arch_ops::SYS_GETPID => {
                        arch_ops::set_ret(&mut regs, 1234);
                    }
                    arch_ops::SYS_CLOCK_GETTIME => {
                        let ns = host.monotonic_nanos();
                        let sec = (ns / 1_000_000_000) as i64;
                        let nsec = (ns % 1_000_000_000) as i64;
                        let mut ts_bytes = [0u8; 16];
                        ts_bytes[0..8].copy_from_slice(&sec.to_le_bytes());
                        ts_bytes[8..16].copy_from_slice(&nsec.to_le_bytes());
                        if guest_write_bytes(&guard.vmas, arch_ops::arg1(&regs), &ts_bytes) {
                            arch_ops::set_ret(&mut regs, 0);
                        } else {
                            arch_ops::set_ret(&mut regs, (-14i64) as u64); // -EFAULT
                        }
                    }
                    arch_ops::SYS_MMAP => {
                        let req_len = arch_ops::arg1(&regs);
                        let Ok(req_usize) = usize::try_from(req_len) else {
                            arch_ops::set_ret(&mut regs, (-22i64) as u64); // -EINVAL
                            continue;
                        };
                        let Some(len_usize) = req_usize
                            .checked_add(PAGE - 1)
                            .map(|n| (n / PAGE) * PAGE)
                            .filter(|&n| n > 0)
                        else {
                            arch_ops::set_ret(&mut regs, (-22i64) as u64); // -EINVAL
                            continue;
                        };
                        let len = len_usize as u64;
                        let prot = linux_prot_to_rvisor(arch_ops::arg2(&regs));
                        let reg = match host.alloc_backing(len_usize) {
                            Ok(r) => r,
                            Err(e) => break Err(format!("mmap alloc_backing: {e:?}")),
                        };
                        let va = next_mmap_va;
                        // Keep every anonymous allocation 2 MiB-aligned for fair huge-page eligibility.
                        next_mmap_va += len.div_ceil(2 * 1024 * 1024) * (2 * 1024 * 1024);
                        match mmap_mode {
                            MmapMode::LazyDemandFault => {}
                            MmapMode::EagerMap => {
                                if let Err(e) = platform.map(
                                    space,
                                    GuestRange::new(va, len),
                                    MapSource::Extents(ExtentRun {
                                        region: reg.id,
                                        offset: 0,
                                        len,
                                    }),
                                    prot,
                                ) {
                                    let _ = host.release_region(reg.id);
                                    break Err(format!("eager map: {e:?}"));
                                }
                            }
                        }
                        guard.vmas.push(Vma {
                            start: va,
                            len,
                            prot,
                            region: reg,
                        });
                        arch_ops::set_ret(&mut regs, va);
                    }
                    arch_ops::SYS_MUNMAP => {
                        let addr = arch_ops::arg0(&regs);
                        let len = usize::try_from(arch_ops::arg1(&regs))
                            .ok()
                            .and_then(|n| n.checked_add(PAGE - 1))
                            .map(|n| ((n / PAGE) * PAGE) as u64)
                            .unwrap_or(0);
                        if len > 0
                            && let Some(pos) = guard
                                .vmas
                                .iter()
                                .position(|v| v.start == addr && v.len == len)
                        {
                            let v = guard.vmas.swap_remove(pos);
                            demand_mapped_pages.retain(|&p| p < v.start || p >= v.start + v.len);
                            let _ = platform.unmap(space, GuestRange::new(v.start, v.len));
                            let _ = host.release_region(v.region.id);
                            arch_ops::set_ret(&mut regs, 0);
                        } else {
                            arch_ops::set_ret(&mut regs, (-22i64) as u64); // -EINVAL
                        }
                    }
                    arch_ops::SYS_WRITE => {
                        let fd = arch_ops::arg0(&regs);
                        let buf = arch_ops::arg1(&regs);
                        let count = arch_ops::arg2(&regs) as usize;
                        // fd 1 is captured; fd 2 is a real host write to /dev/null, as in the other columns.
                        let ret = match (fd, guest_slice(&guard.vmas, buf, count)) {
                            (1, Some(slice)) => {
                                stdout_buf.extend_from_slice(slice);
                                count as u64
                            }
                            (2, Some(slice)) => match devnull.write(slice) {
                                Ok(n) => n as u64,
                                Err(e) => (-i64::from(e.raw_os_error().unwrap_or(5))) as u64,
                            },
                            (1 | 2, None) => (-14i64) as u64,
                            _ => (-9i64) as u64,
                        };
                        arch_ops::set_ret(&mut regs, ret);
                    }
                    arch_ops::SYS_EXIT_GROUP => {
                        exit_code = Some(arch_ops::arg0(&regs) as i32);
                        break Ok(());
                    }
                    other => break Err(format!("unexpected guest syscall nr={other}")),
                },
                Ok(Exit::Fault { addr, access }) => {
                    let page_va = addr & !(PAGE_U64 - 1);
                    let Some(page_end) = page_va.checked_add(PAGE_U64) else {
                        break Err(format!("guest fault page overflow at {addr:#x}"));
                    };
                    let Some(v) = guard.vmas.iter().find(|v| {
                        v.start
                            .checked_add(v.len)
                            .is_some_and(|v_end| page_va >= v.start && page_end <= v_end)
                    }) else {
                        break Err(format!(
                            "unhandled guest fault addr={addr:#x} access={access:?} pc={:#x}",
                            arch_ops::pc(&regs)
                        ));
                    };
                    if access == Access::WRITE && !v.prot.contains(Prot::WRITE) {
                        break Err(format!("write fault on RO VMA at {addr:#x}"));
                    }
                    // Fail fast if a guest faults twice on a page already demand-mapped
                    // (e.g., RO/NX violation on PtracePlatform where `access == Access::UNKNOWN`).
                    if !demand_mapped_pages.insert(page_va) {
                        break Err(format!(
                            "repeated guest fault on already-mapped page {page_va:#x} (access={access:?}, pc={:#x})",
                            arch_ops::pc(&regs)
                        ));
                    }
                    let offset = page_va - v.start;
                    if let Err(e) = platform.map(
                        space,
                        GuestRange::new(page_va, PAGE_U64),
                        MapSource::Extents(ExtentRun {
                            region: v.region.id,
                            offset,
                            len: PAGE_U64,
                        }),
                        v.prot,
                    ) {
                        break Err(format!("demand-map fault at {page_va:#x}: {e:?}"));
                    }
                    fault_count += 1;
                }
                Ok(other) => break Err(format!("unexpected guest exit: {other:?}")),
                Err(e) => break Err(format!("platform.run error: {e:?}")),
            }
        };

        drop(guard);

        run_res?;
        if exit_code != Some(0) {
            return Err(format!("guest exited with {exit_code:?}"));
        }
        let text = String::from_utf8(stdout_buf).map_err(|e| format!("non-utf8 stdout: {e}"))?;
        Ok((text, fault_count))
    }

    fn host_fact(path: &str) -> String {
        fs::read_to_string(path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|e| format!("unreadable ({e})"))
    }

    fn fmt_row(sys_ns: f64, io_ns: f64, pf: &str) -> String {
        format!(
            "syscall={sys_ns:9.2} ns ({:6.3} us) | writeio={io_ns:9.2} ns | {pf}",
            sys_ns / 1_000.0
        )
    }

    pub fn run() {
        let tmp = TempDir::new(arch_ops::ARCH_LABEL);
        let guest_bin = compile_guest(&tmp.0);
        let elf_bytes = fs::read(&guest_bin).expect("read compiled guest ELF64");
        let iters_str = SYSCALL_ITERS.to_string();
        let pages_str = PAGEFAULT_PAGES.to_string();
        let io_str = WRITEIO_ITERS.to_string();

        let runsc_info = detect_runsc();
        println!(
            "=== 3-Column {} Guest Scoreboard (native Linux | runsc | rvisor) ===",
            arch_ops::ARCH_LABEL
        );
        let page_size = run_command_bounded(Command::new("getconf").arg("PAGESIZE"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|e| format!("unknown ({e})"));
        assert!(
            page_size == "4096" || page_size.starts_with("unknown"),
            "scoreboard_guest and this runner assume 4 KiB pages; host page size is {page_size}"
        );
        println!(
            "host: Linux {} | {} CPUs | page {page_size} B | THP enabled {} | shmem_enabled {}",
            host_fact("/proc/sys/kernel/osrelease"),
            std::thread::available_parallelism().map_or(0, |n| n.get()),
            host_fact("/sys/kernel/mm/transparent_hugepage/enabled"),
            host_fact("/sys/kernel/mm/transparent_hugepage/shmem_enabled")
        );
        println!(
            "guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, {} bytes)",
            elf_bytes.len()
        );
        match &runsc_info {
            Some((path, ver)) => println!("runsc comparator: {} ({ver})", path.display()),
            None => println!(
                "runsc comparator: NOT FOUND (`runsc --version` failed for /usr/local/bin/runsc and PATH; cells left empty)"
            ),
        }
        println!(
            "workload args: syscall {SYSCALL_ITERS} getpid (500 warmup) | writeio {WRITEIO_ITERS} x 16 B write(2) to /dev/null (500 warmup) | pagefault {PAGEFAULT_PAGES} pages (4 MiB anonymous mmap)"
        );
        println!(
            "noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`"
        );
        println!();

        // --- Column 1: Native Linux ---
        println!("--- Column 1: Native Linux ---");
        let native_sys_out =
            run_command_bounded(Command::new(&guest_bin).arg("syscall").arg(&iters_str))
                .expect("native syscall");
        let native_io_out = run_command_bounded_stderr(
            Command::new(&guest_bin).arg("writeio").arg(&io_str),
            Stdio::null(),
        )
        .expect("native writeio");
        let native_pf_out =
            run_command_bounded(Command::new(&guest_bin).arg("pagefault").arg(&pages_str))
                .expect("native pagefault");
        let native_sys_ns = parse_kv_f64(&native_sys_out, "syscall_ns").expect("parse native sys");
        let native_io_ns = parse_kv_f64(&native_io_out, "writeio_ns").expect("parse native io");
        let native_pf_us = parse_kv_f64(&native_pf_out, "page_fault_us").expect("parse native pf");
        let native_mf_us =
            parse_kv_f64(&native_pf_out, "mmap_and_fault_us").expect("parse native mf");
        println!(
            "{:<36} | {}",
            "native Linux",
            fmt_row(
                native_sys_ns,
                native_io_ns,
                &format!("page_fault={native_pf_us:7.3} us (mmap+fault={native_mf_us:7.3} us)")
            )
        );

        // `/proc/cpuinfo` exposes the `hypervisor` flag only on x86-64.
        #[cfg(target_arch = "x86_64")]
        let kvm_tag = if fs::read_to_string("/proc/cpuinfo").is_ok_and(|s| {
            s.lines().any(|l| {
                l.starts_with("flags") && l.split_whitespace().any(|tok| tok == "hypervisor")
            })
        }) {
            "nested"
        } else {
            "bare-metal"
        };
        #[cfg(target_arch = "aarch64")]
        let kvm_tag = "nesting unknown (no arm64 check)";

        // --- Column 2: gVisor runsc ---
        println!();
        println!("--- Column 2: gVisor runsc ---");
        if let Some((ref runsc_path, _)) = runsc_info {
            for plat in ["systrap", "kvm", "ptrace"] {
                let runsc = |mode: &str, arg: &str, stderr: Stdio| {
                    let root = tmp.0.join(format!("runsc_{plat}_{mode}"));
                    run_command_bounded_stderr(
                        Command::new(runsc_path)
                            .arg(format!("--root={}", root.display()))
                            .arg("--rootless")
                            .arg("--network=none")
                            .arg(format!("--platform={plat}"))
                            .arg("do")
                            .arg(&guest_bin)
                            .arg(mode)
                            .arg(arg),
                        stderr,
                    )
                };
                let sys_res = runsc("syscall", &iters_str, Stdio::piped())
                    .and_then(|o| parse_kv_f64(&o, "syscall_ns"));
                // stderr goes to /dev/null for writeio, so a failure here shows only the exit status.
                let io_res = runsc("writeio", &io_str, Stdio::null())
                    .and_then(|o| parse_kv_f64(&o, "writeio_ns"));
                let pf_res = runsc("pagefault", &pages_str, Stdio::piped()).and_then(|o| {
                    Ok((
                        parse_kv_f64(&o, "page_fault_us")?,
                        parse_kv_f64(&o, "mmap_and_fault_us")?,
                    ))
                });

                let label = match plat {
                    "kvm" => format!("runsc --platform=kvm ({kvm_tag})"),
                    _ => format!("runsc --platform={plat}"),
                };
                match (sys_res, io_res, pf_res) {
                    (Ok(sns), Ok(ions), Ok((pus, mus))) => println!(
                        "{label:<36} | {}",
                        fmt_row(
                            sns,
                            ions,
                            &format!("page_fault={pus:7.3} us (mmap+fault={mus:7.3} us)")
                        )
                    ),
                    (s, io, p) => println!(
                        "{label:<36} | unavailable (syscall={s:?}, writeio={io:?}, pagefault={p:?})"
                    ),
                }
            }
        } else {
            println!("{:<36} | empty (runsc not installed on this host)", "runsc");
        }

        // --- Column 3: rvisor Platform backends (same ELF64 binary) ---
        println!();
        println!("--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---");
        let host = LinuxHost::new();
        let devnull = fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .expect("open /dev/null");

        let run_rvisor_backend = |label: &str, plat: &dyn Platform, base_id: u32| {
            let run = |id: u32, args: &[&str], mode: MmapMode| {
                let mut argv = vec!["scoreboard_guest"];
                argv.extend_from_slice(args);
                run_elf_on_platform(&host, plat, &devnull, base_id + id, &elf_bytes, &argv, mode)
                    .unwrap_or_else(|e| panic!("{label} {args:?} {mode:?}: {e}"))
            };
            let (sys_out, _) = run(0, &["syscall", &iters_str], MmapMode::LazyDemandFault);
            let sns = parse_kv_f64(&sys_out, "syscall_ns").expect("parse rvisor sys");
            let (io_out, _) = run(1, &["writeio", &io_str], MmapMode::LazyDemandFault);
            let ions = parse_kv_f64(&io_out, "writeio_ns").expect("parse rvisor io");

            let (pf_lazy_out, lazy_faults) =
                run(2, &["pagefault", &pages_str], MmapMode::LazyDemandFault);
            let lazy_pus = parse_kv_f64(&pf_lazy_out, "page_fault_us").expect("parse lazy pf");
            let lazy_mus = parse_kv_f64(&pf_lazy_out, "mmap_and_fault_us").expect("parse lazy mf");

            let (pf_eager_out, eager_faults) =
                run(3, &["pagefault", &pages_str], MmapMode::EagerMap);
            let eager_pus = parse_kv_f64(&pf_eager_out, "page_fault_us").expect("parse eager pf");
            let eager_mus =
                parse_kv_f64(&pf_eager_out, "mmap_and_fault_us").expect("parse eager mf");

            println!(
                "{label:<36} | {}",
                fmt_row(
                    sns,
                    ions,
                    &format!(
                        "lazy_pf={lazy_pus:7.3} us (mmap+pf={lazy_mus:7.3} us, faults={lazy_faults}) | eager_mmap={eager_pus:6.3} us (mmap+pf={eager_mus:6.3} us, faults={eager_faults})"
                    )
                )
            );
        };

        let systrap_spin = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
        let systrap_futex = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
            .expect("SeccompTrapPlatform::pure_futex");
        run_rvisor_backend("rvisor SeccompTrap (spin_ns=50us)", &systrap_spin, 10);
        run_rvisor_backend("rvisor SeccompTrap (spin_ns=0)", &systrap_futex, 20);

        #[cfg(target_arch = "x86_64")]
        {
            use rvisor_kernel_core::PlatformError;
            use rvisor_kernel_platform::KvmPlatform;

            match KvmPlatform::new() {
                Ok(kvm) => run_rvisor_backend(&format!("rvisor KvmPlatform ({kvm_tag})"), &kvm, 30),
                Err(PlatformError::Unsupported) => println!(
                    "{:<36} | skipped (/dev/kvm unavailable)",
                    "rvisor KvmPlatform"
                ),
                Err(e) => panic!("unexpected KvmPlatform::new error: {e:?}"),
            }
        }
        #[cfg(target_arch = "aarch64")]
        println!(
            "{:<36} | skipped (no arm64 KvmPlatform yet)",
            "rvisor KvmPlatform"
        );

        let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
        run_rvisor_backend("rvisor PtracePlatform", &ptrace, 40);
    }
}
