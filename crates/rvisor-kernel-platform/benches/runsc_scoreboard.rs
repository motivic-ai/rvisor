//! Three-column x86-64 guest syscall & page-fault scoreboard:
//!   `native Linux` | `runsc` (gVisor) | `rvisor` (`Platform` backends)
//!
//! Compiles `benches/guests/scoreboard_guest.c` once into an isolated temporary
//! directory (`-O2 -static -nostdlib -no-pie -fno-stack-protector`, ~9.5 KiB
//! ELF64 using only `write`, `mmap`, `munmap`, `getpid`, `clock_gettime`,
//! `exit_group`) and executes that exact same static ELF64 binary in one run on
//! the same host across:
//! 1. **Native Linux** (host kernel directly)
//! 2. **`runsc`** (`--platform=systrap`, `--platform=kvm`, `--platform=ptrace`),
//!    recording the exact `runsc --version` and leaving any unavailable cell
//!    empty with the exact reason.
//! 3. **`rvisor`** (`SeccompTrapPlatform`, `KvmPlatform`, `PtracePlatform`) via
//!    a minimal 6-syscall ELF64 loader + lazy/eager anonymous MM shim (distinct
//!    from full `rvisor-warden`, labeled explicitly in output).
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("runsc_scoreboard benchmark currently requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_scoreboard::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_scoreboard {
    use std::fs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, PlatformError,
        Prot, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{
        KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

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

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn wait_with_timeout(mut self, timeout: Duration) -> Result<(i32, String, String), String> {
            let child = self.0.as_mut().expect("child present");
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
            let mut stdout = String::new();
            let mut stderr = String::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = out.read_to_string(&mut stdout);
            }
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            self.0 = None;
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
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
            if addr >= v.start && end <= v.start + v.len {
                let off = (addr - v.start) as usize;
                // SAFETY: `v.region.base` owns `v.len` bytes mapped in the warden.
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
            if addr >= v.start && end <= v.start + v.len {
                let off = (addr - v.start) as usize;
                // SAFETY: `v.region.base` owns `v.len` writable bytes mapped in the warden.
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

    fn run_elf_on_platform(
        host: &LinuxHost,
        platform: &dyn Platform,
        vcpu_id: u32,
        elf_bytes: &[u8],
        argv: &[&str],
        mmap_mode: MmapMode,
    ) -> Result<(String, u64), String> {
        assert!(
            elf_bytes.len() >= 64 && &elf_bytes[0..4] == b"\x7fELF" && elf_bytes[4] == 2,
            "expected ELF64 guest binary"
        );
        let e_entry = read_u64_le(elf_bytes, 24);
        let e_phoff = read_u64_le(elf_bytes, 32) as usize;
        let e_phentsize = read_u16_le(elf_bytes, 54) as usize;
        let e_phnum = read_u16_le(elf_bytes, 56) as usize;

        let space = platform
            .new_address_space()
            .map_err(|e| format!("new_address_space: {e:?}"))?;
        let mut vmas: Vec<Vma> = Vec::new();

        // 1. Load all PT_LOAD segments into fresh backings.
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            let p_type = read_u32_le(elf_bytes, off);
            if p_type != PT_LOAD {
                continue;
            }
            let p_flags = read_u32_le(elf_bytes, off + 4);
            let p_offset = read_u64_le(elf_bytes, off + 8) as usize;
            let p_vaddr = read_u64_le(elf_bytes, off + 16);
            let p_filesz = read_u64_le(elf_bytes, off + 32) as usize;
            let p_memsz = read_u64_le(elf_bytes, off + 40) as usize;
            if p_memsz == 0 {
                continue;
            }
            let seg_start = p_vaddr & !(PAGE_U64 - 1);
            let page_delta = (p_vaddr - seg_start) as usize;
            let seg_len = (page_delta + p_memsz).div_ceil(PAGE) * PAGE;
            let reg = host
                .alloc_backing(seg_len)
                .map_err(|e| format!("alloc PT_LOAD backing: {e:?}"))?;
            // SAFETY: `reg.base` owns `seg_len` freshly zeroed writable bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    elf_bytes[p_offset..p_offset + p_filesz].as_ptr(),
                    (reg.base + page_delta) as *mut u8,
                    p_filesz,
                );
            }
            let prot = elf_prot(p_flags);
            platform
                .map(
                    space,
                    GuestRange::new(seg_start, seg_len as u64),
                    MapSource::Extents(ExtentRun {
                        region: reg.id,
                        offset: 0,
                        len: seg_len as u64,
                    }),
                    prot,
                )
                .map_err(|e| format!("map PT_LOAD: {e:?}"))?;
            vmas.push(Vma {
                start: seg_start,
                len: seg_len as u64,
                prot,
                region: reg,
            });
        }

        // 2. Map 64 KiB guest stack with Linux initial SysV stack layout (argc, argv[], NULL, NULL, auxv=0).
        let stack_va = 0x0000_0000_7000_0000u64;
        let stack_len = 16 * PAGE;
        let stack_reg = host
            .alloc_backing(stack_len)
            .map_err(|e| format!("alloc stack: {e:?}"))?;
        let stack_top = stack_va + stack_len as u64;
        let mut sp = stack_top;

        let mut argv_ptrs = Vec::with_capacity(argv.len());
        for &arg in argv.iter().rev() {
            let bytes = arg.as_bytes();
            sp -= (bytes.len() + 1) as u64;
            let dst = (stack_reg.base + (sp - stack_va) as usize) as *mut u8;
            // SAFETY: `sp` lies strictly inside `[stack_va, stack_top)`.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                *dst.add(bytes.len()) = 0;
            }
            argv_ptrs.push(sp);
        }
        argv_ptrs.reverse();

        // Align down to 16 bytes, then push [argc, argv[0..], NULL, envp=NULL, AT_NULL=0, 0].
        let words_needed = 1 + argv_ptrs.len() + 1 + 1 + 2;
        sp &= !15u64;
        sp -= (words_needed * 8) as u64;
        sp &= !15u64;

        let mut cursor = sp;
        let mut push_u64 = |val: u64| {
            let dst = (stack_reg.base + (cursor - stack_va) as usize) as *mut u64;
            // SAFETY: `cursor` is 8-byte aligned within `stack_reg`.
            unsafe {
                core::ptr::write_volatile(dst, val);
            }
            cursor += 8;
        };
        push_u64(argv_ptrs.len() as u64);
        for ptr in argv_ptrs {
            push_u64(ptr);
        }
        push_u64(0); // argv terminator
        push_u64(0); // envp terminator
        push_u64(0); // AT_NULL
        push_u64(0);

        platform
            .map(
                space,
                GuestRange::new(stack_va, stack_len as u64),
                MapSource::Extents(ExtentRun {
                    region: stack_reg.id,
                    offset: 0,
                    len: stack_len as u64,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .map_err(|e| format!("map stack: {e:?}"))?;
        vmas.push(Vma {
            start: stack_va,
            len: stack_len as u64,
            prot: Prot::READ.union(Prot::WRITE),
            region: stack_reg,
        });

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: CpuFeatures::default(),
            })
            .map_err(|e| format!("new_vcpu: {e:?}"))?;

        let mut regs = X86_64::init_user_regs(e_entry, sp);
        let mut next_mmap_va = 0x0000_0001_0000_0000u64; // 2 MiB-aligned anonymous bump allocator
        let mut stdout_buf = Vec::new();
        let mut fault_count = 0u64;
        let mut exit_code: Option<i32> = None;

        let run_res: Result<(), String> = loop {
            match platform.run(vcpu, space, &mut regs) {
                Ok(Exit::Syscall) => match regs.orig_rax {
                    SYS_GETPID => {
                        regs.rax = 1234;
                    }
                    SYS_CLOCK_GETTIME => {
                        let ns = host.monotonic_nanos();
                        let sec = (ns / 1_000_000_000) as i64;
                        let nsec = (ns % 1_000_000_000) as i64;
                        let mut ts_bytes = [0u8; 16];
                        ts_bytes[0..8].copy_from_slice(&sec.to_le_bytes());
                        ts_bytes[8..16].copy_from_slice(&nsec.to_le_bytes());
                        if guest_write_bytes(&vmas, regs.rsi, &ts_bytes) {
                            regs.rax = 0;
                        } else {
                            regs.rax = (-14i64) as u64; // -EFAULT
                        }
                    }
                    SYS_MMAP => {
                        let req_len = regs.rsi;
                        let len = ((req_len as usize).div_ceil(PAGE) * PAGE) as u64;
                        let prot = linux_prot_to_rvisor(regs.rdx);
                        let reg = match host.alloc_backing(len as usize) {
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
                        vmas.push(Vma {
                            start: va,
                            len,
                            prot,
                            region: reg,
                        });
                        regs.rax = va;
                    }
                    SYS_MUNMAP => {
                        let addr = regs.rdi;
                        let len = ((regs.rsi as usize).div_ceil(PAGE) * PAGE) as u64;
                        if let Some(pos) = vmas.iter().position(|v| v.start == addr && v.len == len)
                        {
                            let v = vmas.swap_remove(pos);
                            let _ = platform.unmap(space, GuestRange::new(v.start, v.len));
                            let _ = host.release_region(v.region.id);
                            regs.rax = 0;
                        } else {
                            regs.rax = (-22i64) as u64; // -EINVAL
                        }
                    }
                    SYS_WRITE => {
                        let fd = regs.rdi;
                        let buf = regs.rsi;
                        let count = regs.rdx as usize;
                        if fd == 1 || fd == 2 {
                            if let Some(slice) = guest_slice(&vmas, buf, count) {
                                stdout_buf.extend_from_slice(slice);
                                regs.rax = count as u64;
                            } else {
                                regs.rax = (-14i64) as u64;
                            }
                        } else {
                            regs.rax = (-9i64) as u64;
                        }
                    }
                    SYS_EXIT_GROUP => {
                        exit_code = Some(regs.rdi as i32);
                        break Ok(());
                    }
                    other => break Err(format!("unexpected guest syscall nr={other}")),
                },
                Ok(Exit::Fault { addr, access }) => {
                    let page_va = addr & !(PAGE_U64 - 1);
                    let Some(v) = vmas
                        .iter()
                        .find(|v| page_va >= v.start && page_va + PAGE_U64 <= v.start + v.len)
                    else {
                        break Err(format!(
                            "unhandled guest fault addr={addr:#x} access={access:?} rip={:#x}",
                            regs.rip
                        ));
                    };
                    if access == Access::WRITE && !v.prot.contains(Prot::WRITE) {
                        break Err(format!("write fault on RO VMA at {addr:#x}"));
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

        let _ = platform.destroy_vcpu(vcpu);
        let _ = platform.destroy_address_space(space);
        for v in vmas {
            let _ = host.release_region(v.region.id);
        }

        run_res?;
        if exit_code != Some(0) {
            return Err(format!("guest exited with {exit_code:?}"));
        }
        let text = String::from_utf8(stdout_buf).map_err(|e| format!("non-utf8 stdout: {e}"))?;
        Ok((text, fault_count))
    }

    pub fn run() {
        let tmp = TempDir::new("x86-64");
        let guest_bin = compile_guest(&tmp.0);
        let elf_bytes = fs::read(&guest_bin).expect("read compiled guest ELF64");
        let iters_str = SYSCALL_ITERS.to_string();
        let pages_str = PAGEFAULT_PAGES.to_string();

        let runsc_info = detect_runsc();
        println!("=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===");
        println!(
            "guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, {} bytes)",
            elf_bytes.len()
        );
        match &runsc_info {
            Some((path, ver)) => println!("runsc comparator: {} ({ver})", path.display()),
            None => println!("runsc comparator: NOT FOUND (cells left empty)"),
        }
        println!(
            "workload args: syscall {SYSCALL_ITERS} iters (500 warmup) | pagefault {PAGEFAULT_PAGES} pages (4 MiB anonymous mmap)"
        );
        println!();

        // --- Column 1: Native Linux ---
        println!("--- Column 1: Native Linux ---");
        let native_sys_out =
            run_command_bounded(Command::new(&guest_bin).arg("syscall").arg(&iters_str))
                .expect("native syscall");
        let native_pf_out =
            run_command_bounded(Command::new(&guest_bin).arg("pagefault").arg(&pages_str))
                .expect("native pagefault");
        let native_sys_ns = parse_kv_f64(&native_sys_out, "syscall_ns").expect("parse native sys");
        let native_pf_us = parse_kv_f64(&native_pf_out, "page_fault_us").expect("parse native pf");
        let native_mf_us =
            parse_kv_f64(&native_pf_out, "mmap_and_fault_us").expect("parse native mf");
        println!(
            "native Linux                         | syscall={:9.2} ns ({:6.3} us) | page_fault={:7.3} us (mmap+fault={:7.3} us)",
            native_sys_ns,
            native_sys_ns / 1_000.0,
            native_pf_us,
            native_mf_us
        );

        let is_nested_virt = fs::read_to_string("/proc/cpuinfo")
            .map(|s| {
                s.lines()
                    .any(|l| l.starts_with("flags") && l.contains("hypervisor"))
            })
            .unwrap_or(false);
        let kvm_tag = if is_nested_virt {
            "nested"
        } else {
            "bare-metal"
        };

        // --- Column 2: gVisor runsc ---
        println!();
        println!("--- Column 2: gVisor runsc ---");
        if let Some((ref runsc_path, _)) = runsc_info {
            for plat in ["systrap", "kvm", "ptrace"] {
                let root_sys = tmp.0.join(format!("runsc_{plat}_sys"));
                let root_pf = tmp.0.join(format!("runsc_{plat}_pf"));
                let sys_res = run_command_bounded(
                    Command::new(runsc_path)
                        .arg(format!("--root={}", root_sys.display()))
                        .arg("--rootless")
                        .arg("--network=none")
                        .arg(format!("--platform={plat}"))
                        .arg("do")
                        .arg(&guest_bin)
                        .arg("syscall")
                        .arg(&iters_str),
                )
                .and_then(|o| parse_kv_f64(&o, "syscall_ns"));

                let pf_res = run_command_bounded(
                    Command::new(runsc_path)
                        .arg(format!("--root={}", root_pf.display()))
                        .arg("--rootless")
                        .arg("--network=none")
                        .arg(format!("--platform={plat}"))
                        .arg("do")
                        .arg(&guest_bin)
                        .arg("pagefault")
                        .arg(&pages_str),
                )
                .and_then(|o| {
                    Ok((
                        parse_kv_f64(&o, "page_fault_us")?,
                        parse_kv_f64(&o, "mmap_and_fault_us")?,
                    ))
                });

                let label = match plat {
                    "kvm" => format!("runsc --platform=kvm ({kvm_tag})"),
                    "systrap" => "runsc --platform=systrap".to_string(),
                    _ => "runsc --platform=ptrace".to_string(),
                };
                match (sys_res, pf_res) {
                    (Ok(sns), Ok((pus, mus))) => println!(
                        "{label:<36} | syscall={sns:9.2} ns ({:6.3} us) | page_fault={pus:7.3} us (mmap+fault={mus:7.3} us)",
                        sns / 1_000.0
                    ),
                    (s, p) => {
                        println!("{label:<36} | unavailable (syscall={s:?}, pagefault={p:?})")
                    }
                }
            }
        } else {
            println!("runsc                                | skipped (binary not found)");
        }

        // --- Column 3: rvisor Platform backends (same ELF64 binary) ---
        println!();
        println!("--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---");
        let host = LinuxHost::new();

        let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
        let systrap_spin = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
        let systrap_futex = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
            .expect("SeccompTrapPlatform::pure_futex");
        let kvm_opt = match KvmPlatform::new() {
            Ok(k) => Some(k),
            Err(PlatformError::Unsupported) => None,
            Err(e) => panic!("unexpected KvmPlatform::new error: {e:?}"),
        };

        let run_rvisor_backend = |label: &str, plat: &dyn Platform, base_id: u32| {
            let (sys_out, _) = run_elf_on_platform(
                &host,
                plat,
                base_id,
                &elf_bytes,
                &["scoreboard_guest", "syscall", &iters_str],
                MmapMode::LazyDemandFault,
            )
            .expect("rvisor syscall run");
            let sns = parse_kv_f64(&sys_out, "syscall_ns").expect("parse rvisor sys");

            let (pf_lazy_out, lazy_faults) = run_elf_on_platform(
                &host,
                plat,
                base_id + 1,
                &elf_bytes,
                &["scoreboard_guest", "pagefault", &pages_str],
                MmapMode::LazyDemandFault,
            )
            .expect("rvisor lazy pagefault run");
            let lazy_pus = parse_kv_f64(&pf_lazy_out, "page_fault_us").expect("parse lazy pf");
            let lazy_mus = parse_kv_f64(&pf_lazy_out, "mmap_and_fault_us").expect("parse lazy mf");

            let (pf_eager_out, eager_faults) = run_elf_on_platform(
                &host,
                plat,
                base_id + 2,
                &elf_bytes,
                &["scoreboard_guest", "pagefault", &pages_str],
                MmapMode::EagerMap,
            )
            .expect("rvisor eager pagefault run");
            let eager_pus = parse_kv_f64(&pf_eager_out, "page_fault_us").expect("parse eager pf");
            let eager_mus =
                parse_kv_f64(&pf_eager_out, "mmap_and_fault_us").expect("parse eager mf");

            println!(
                "{label:<36} | syscall={sns:9.2} ns ({:6.3} us) | lazy_pf={lazy_pus:7.3} us (mmap+pf={lazy_mus:7.3} us, faults={lazy_faults}) | eager_mmap={eager_pus:6.3} us (mmap+pf={eager_mus:6.3} us, faults={eager_faults})",
                sns / 1_000.0,
            );
        };

        run_rvisor_backend("rvisor SeccompTrap (spin_ns=50us)", &systrap_spin, 10);
        run_rvisor_backend("rvisor SeccompTrap (spin_ns=0)", &systrap_futex, 20);
        if let Some(ref kvm) = kvm_opt {
            let kvm_label = format!("rvisor KvmPlatform ({kvm_tag})");
            run_rvisor_backend(&kvm_label, kvm, 30);
        } else {
            println!(
                "{:<36} | skipped (/dev/kvm unavailable)",
                "rvisor KvmPlatform"
            );
        }
        run_rvisor_backend("rvisor PtracePlatform", &ptrace, 40);
    }
}
