//! Without-KVM syscall comparison benchmark:
//!   `native Linux` | `runsc --platform=systrap` |
//!   `rvisor SeccompTrapPlatform (unpatched SECCOMP_RET_TRAP)` |
//!   `rvisor K3 + syscall-site patching (forked prototype stub, 0 SIGSYS on hot sites)` |
//!   `rvisor K4 (x86-64 MPK/PKU hardware probe + in-process patched trampoline lower bound)`
//!
//! Executes the exact same freestanding static ELF64 guest binary
//! (`benches/guests/scoreboard_guest.c`) in one run on the same host, verifies
//! `MAP_PRIVATE` CoW immutability of shared backing `memfd`s (Hazard `B:F7.2`),
//! probes `CPUID(7,0).ECX` (`PKU`/`OSPKE`) + `SYS_pkey_alloc(0, 0)` live, and
//! prints the plain security trade-off of K4 right beside its number.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4`

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("k3_patch_and_k4 benchmark requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    x86_64_k3_k4::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_k3_k4 {
    use core::arch::{asm, naked_asm};
    use core::ffi::{c_char, c_int, c_long, c_void};
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::collections::HashMap;
    use std::fs;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::{CpuFeatures, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};

    // -----------------------------------------------------------------------
    // Linux x86-64 syscall / mmap / seccomp / sigaction constants
    // -----------------------------------------------------------------------

    const PAGE: usize = 4096;
    const PAGE_U64: u64 = 4096;

    const SYS_WRITE: u64 = 1;
    const SYS_MPROTECT: c_long = 10;
    const SYS_RT_SIGACTION: c_long = 13;
    const SYS_RT_SIGRETURN: c_long = 15;
    const SYS_GETPID: u64 = 39;
    const SYS_FORK: c_long = 57;
    const SYS_WAIT4: c_long = 61;
    const SYS_KILL: c_long = 62;
    const SYS_FTRUNCATE: c_long = 77;
    const SYS_PRCTL: c_long = 157;
    const SYS_CLOCK_GETTIME: u64 = 228;
    const SYS_EXIT_GROUP: u64 = 231;
    const SYS_SECCOMP: c_long = 317;
    const SYS_MEMFD_CREATE: c_long = 319;
    const SYS_PKEY_MPROTECT: c_long = 329;
    const SYS_PKEY_ALLOC: c_long = 330;
    const SYS_PKEY_FREE: c_long = 331;

    const PROT_NONE: c_int = 0x0;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;

    const MAP_SHARED: c_int = 0x01;
    const MAP_PRIVATE: c_int = 0x02;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_FIXED_NOREPLACE: c_int = 0x10_0000;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    const SIGKILL: c_int = 9;
    const SIGSYS: c_int = 31;
    const SA_SIGINFO: u64 = 0x0000_0004;
    const SA_RESTORER: u64 = 0x0400_0000;
    const SIGSET_SIZE: usize = 8;

    const PR_SET_NO_NEW_PRIVS: c_long = 38;
    const SECCOMP_SET_MODE_FILTER: c_long = 1;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

    // BPF instruction opcodes for seccomp filter.
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_JMP_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;
    const OFF_SECCOMP_NR: u32 = 0;
    const OFF_SECCOMP_ARCH: u32 = 4;
    const OFF_SECCOMP_IP_HI: u32 = 12;

    // Linux x86-64 `ucontext_t` GPR offsets (`uc_mcontext.gregs`).
    const UC_R8: usize = 40;
    const UC_R9: usize = 48;
    const UC_R10: usize = 56;
    const UC_RDI: usize = 104;
    const UC_RSI: usize = 112;
    const UC_RDX: usize = 136;
    const UC_RAX: usize = 144;
    const UC_RSP: usize = 160;
    const UC_RIP: usize = 168;

    const PT_LOAD: u32 = 1;
    const PF_X: u32 = 1;
    const PF_W: u32 = 2;
    const PF_R: u32 = 4;

    const SYSCALL_ITERS: u64 = 20_000;
    const HOT_PATCH_THRESHOLD: u64 = 4;
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(30);
    const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(500);

    // Fixed low-VA trampoline & shared-memory layout inside K3 stub (within ±2 GiB of 0x40_0000).
    const K3_CODE_VA: u64 = 0x0080_0000;
    const K3_SLOTS_VA: u64 = 0x0080_1000;
    const K3_SHM_VA: u64 = 0x0081_0000;
    const K3_GUEST_STACK_TOP: u64 = 0x0070_0000;
    const K3_GUEST_STACK_PAGES: u64 = 16; // 64 KiB
    const K3_GUEST_MMAP_BASE: u64 = 0x1000_0000;

    // K4 in-process fixed low-VA trampoline & warden stack (within ±2 GiB of 0x40_0000).
    const K4_CODE_VA: u64 = 0x0090_0000;
    const K4_SLOTS_VA: u64 = 0x0090_1000;
    const K4_STACK_VA: u64 = 0x0091_0000;
    const K4_STACK_SIZE: usize = 64 * 1024;

    const STATE_STUB_READY: u32 = 1;
    const STATE_WARDEN_CMD: u32 = 2;
    const STATE_STUB_RUNNING: u32 = 3;
    const STATE_STUB_EXIT: u32 = 4;
    const STATE_STUB_DEAD: u32 = 5;

    const EXIT_SIGSYS: u32 = 1;
    const EXIT_PATCHED: u32 = 2;

    #[repr(C)]
    struct KernelSigAction {
        handler: usize,
        flags: u64,
        restorer: usize,
        mask: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    unsafe extern "C" {
        fn syscall(num: c_long, ...) -> c_long;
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

    // -----------------------------------------------------------------------
    // Hardware x86-64 MPK/PKU probe (`CPUID(7,0).ECX` + `SYS_pkey_alloc`)
    // -----------------------------------------------------------------------

    struct PkuProbe {
        cpuid_pku: bool,
        cpuid_ospke: bool,
        pkey_alloc_rc: i64,
        pkey_alloc_errno: i32,
        hardware_usable: bool,
    }

    fn probe_hardware_pku() -> PkuProbe {
        let ecx: u32;
        // SAFETY: `cpuid` leaf 7 subleaf 0 is standard on x86-64; preserve `rbx` via `xchg`/`mov`.
        unsafe {
            let mut out_ecx: u32;
            asm!(
                "push rbx",
                "mov eax, 7",
                "xor ecx, ecx",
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
        let cpuid_pku = ((ecx >> 3) & 1) != 0;
        let cpuid_ospke = ((ecx >> 4) & 1) != 0;

        // SAFETY: `SYS_pkey_alloc(flags=0, access_rights=0)`.
        let rc = unsafe { syscall(SYS_PKEY_ALLOC, 0i64, 0i64) } as i64;
        let errno = if rc < 0 {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        } else {
            // Free immediately so the probe leaves zero leaked protection keys.
            // SAFETY: Valid key returned by `SYS_pkey_alloc`.
            unsafe {
                let _ = syscall(SYS_PKEY_FREE, rc);
            }
            0
        };
        let hardware_usable = cpuid_pku && cpuid_ospke && rc >= 0;
        PkuProbe {
            cpuid_pku,
            cpuid_ospke,
            pkey_alloc_rc: rc,
            pkey_alloc_errno: errno,
            hardware_usable,
        }
    }

    // -----------------------------------------------------------------------
    // Position-independent x86-64 post-syscall instruction decoder & patcher
    // -----------------------------------------------------------------------

    /// Recognize a position-independent, non-branching x86-64 instruction of length >= 3
    /// immediately following a 2-byte `syscall` (`0f 05`) on the same 4 KiB page.
    ///
    /// Returns `Some(len)` when `[syscall_va .. syscall_va + 2 + len)` can be safely
    /// replaced with `e9 <rel32>` (5 bytes) + NOP padding and the post-syscall instruction
    /// relocated verbatim into the per-site micro-stub. Returns `None` otherwise so the
    /// site safely falls back to `SECCOMP_RET_TRAP` (`SIGSYS`).
    fn decode_relocatable_post_syscall(bytes: &[u8]) -> Option<usize> {
        if bytes.len() < 3 {
            return None;
        }
        let b0 = bytes[0];
        // `mov r32, imm32` (5 bytes, e.g. `b8 0b 00 00 00`).
        if (0xb8..=0xbf).contains(&b0) {
            return (bytes.len() >= 5).then_some(5);
        }
        // REX prefix (`0x40..=0x4f`) followed by common register/memory ALU/MOV/IMUL ops.
        if (0x40..=0x4f).contains(&b0) {
            let op = bytes[1];
            let modrm = bytes[2];
            let mod_bits = modrm >> 6;
            let rm = modrm & 7;
            // Reject RIP-relative addressing (`mod=0, rm=5`).
            if mod_bits == 0 && rm == 5 {
                return None;
            }
            match mod_bits {
                3 => {
                    // Register-register operations:
                    if matches!(
                        op,
                        0x01 | 0x03 | 0x29 | 0x2b | 0x31 | 0x33 | 0x39 | 0x3b | 0x85 | 0x89 | 0x8b
                    ) {
                        return Some(3);
                    }
                    if op == 0x83 && bytes.len() >= 4 {
                        return Some(4);
                    }
                    if op == 0x81 && bytes.len() >= 7 {
                        return Some(7);
                    }
                }
                1 => {
                    // Base (+ optional SIB) + disp8:
                    let sib = usize::from(rm == 4);
                    if matches!(
                        op,
                        0x01 | 0x03 | 0x29 | 0x2b | 0x31 | 0x33 | 0x39 | 0x3b | 0x85 | 0x89 | 0x8b
                    ) {
                        let len = 3 + sib + 1;
                        return (bytes.len() >= len).then_some(len);
                    }
                    if op == 0x69 {
                        // `imul r64, r/m64, imm32`
                        let len = 3 + sib + 1 + 4;
                        return (bytes.len() >= len).then_some(len);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn build_jmp_rel32_patch(from_va: u64, to_va: u64, total_len: usize) -> Option<Vec<u8>> {
        if total_len < 5 {
            return None;
        }
        let rel = (to_va as i64) - ((from_va + 5) as i64);
        let rel32 = i32::try_from(rel).ok()?;
        let mut out = Vec::with_capacity(total_len);
        out.push(0xe9);
        out.extend_from_slice(&rel32.to_le_bytes());
        while out.len() < total_len {
            out.push(0x90); // NOP padding
        }
        Some(out)
    }

    /// Build a per-site 64-byte micro-stub at `slot_va`:
    /// - Sets `rcx = next_rip` (architectural post-`syscall` RIP)
    /// - Sets `r11 = slot_resume_va`
    /// - Jumps to `common_tramp_va`
    /// - At `slot_resume_va`: executes `post_insn` verbatim, then `jmp resume_va`.
    fn build_forward_micro_stub(
        slot_va: u64,
        next_rip: u64,
        common_tramp_va: u64,
        post_insn: &[u8],
        resume_va: u64,
        optional_mov_eax_imm: Option<u32>,
    ) -> Option<Vec<u8>> {
        let mut buf = Vec::with_capacity(64);
        if let Some(nr) = optional_mov_eax_imm {
            buf.push(0xb8); // mov eax, imm32
            buf.extend_from_slice(&nr.to_le_bytes());
        }
        // `mov rcx, next_rip` (10 bytes: `48 b9 <u64>`)
        buf.extend_from_slice(&[0x48, 0xb9]);
        buf.extend_from_slice(&next_rip.to_le_bytes());
        // `lea r11, [rip + 5]` (7 bytes: points right past the 5-byte `jmp rel32` below)
        buf.extend_from_slice(&[0x4c, 0x8d, 0x1d, 0x05, 0x00, 0x00, 0x00]);
        // `jmp common_tramp_va` (5 bytes)
        let jmp_from = slot_va + buf.len() as u64;
        let rel_common = i32::try_from((common_tramp_va as i64) - ((jmp_from + 5) as i64)).ok()?;
        buf.push(0xe9);
        buf.extend_from_slice(&rel_common.to_le_bytes());
        // `slot_resume:` relocated post-syscall instruction + `jmp resume_va`
        buf.extend_from_slice(post_insn);
        let back_from = slot_va + buf.len() as u64;
        let rel_back = i32::try_from((resume_va as i64) - ((back_from + 5) as i64)).ok()?;
        buf.push(0xe9);
        buf.extend_from_slice(&rel_back.to_le_bytes());
        if buf.len() > 64 {
            return None;
        }
        Some(buf)
    }

    // -----------------------------------------------------------------------
    // TempDir & bounded subprocess helpers
    // -----------------------------------------------------------------------

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-k3k4-{tag}-{pid}-{seq}"));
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
        fn wait_with_timeout(mut self, timeout: Duration) -> Result<(i32, String, String), String> {
            let child = self.0.as_mut().expect("child present");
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

    fn run_cmd_bounded(cmd: &mut Command) -> Result<String, String> {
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
        run_cmd_bounded(Command::new("cc").args([
            "-O2",
            "-static",
            "-nostdlib",
            "-no-pie",
            "-fno-stack-protector",
            "-fno-builtin",
            "-o",
            bin.to_str().unwrap(),
            src.to_str().unwrap(),
        ]))
        .expect("compile freestanding scoreboard_guest.c");
        bin
    }

    fn detect_runsc() -> Option<(PathBuf, String)> {
        for cand in [
            PathBuf::from("/usr/local/bin/runsc"),
            PathBuf::from("runsc"),
        ] {
            if let Ok(ver) = run_cmd_bounded(Command::new(&cand).arg("--version")) {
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

    // -----------------------------------------------------------------------
    // 1. Existing unpatched `SeccompTrapPlatform` baseline runner
    // -----------------------------------------------------------------------

    struct BaselineVma {
        start: u64,
        len: u64,
        prot: Prot,
        region: HostRegion,
    }

    fn base_slice(vmas: &[BaselineVma], addr: u64, len: usize) -> Option<&[u8]> {
        let end = addr.checked_add(len as u64)?;
        for v in vmas {
            let v_end = v.start.checked_add(v.len)?;
            if v.prot.contains(Prot::READ) && addr >= v.start && end <= v_end {
                let off = (addr - v.start) as usize;
                // SAFETY: Valid region owned by `v`.
                return Some(unsafe {
                    core::slice::from_raw_parts((v.region.base + off) as *const u8, len)
                });
            }
        }
        None
    }

    fn base_slice_mut(vmas: &mut [BaselineVma], addr: u64, len: usize) -> Option<&mut [u8]> {
        let end = addr.checked_add(len as u64)?;
        for v in vmas.iter_mut() {
            let v_end = v.start.checked_add(v.len)?;
            if v.prot.contains(Prot::WRITE) && addr >= v.start && end <= v_end {
                let off = (addr - v.start) as usize;
                // SAFETY: Valid writable region owned by `v`.
                return Some(unsafe {
                    core::slice::from_raw_parts_mut((v.region.base + off) as *mut u8, len)
                });
            }
        }
        None
    }

    fn run_unpatched_systrap(elf: &[u8], argv: &[&str]) -> Result<String, String> {
        let host = LinuxHost::new();
        let platform = SeccompTrapPlatform::with_registry(host.registry())
            .map_err(|e| format!("SeccompTrapPlatform::with_registry: {e:?}"))?;
        let space = platform
            .new_address_space()
            .map_err(|e| format!("new_address_space: {e:?}"))?;
        let vcpu = VcpuId(1);
        platform
            .new_vcpu(&VcpuConfig {
                id: vcpu,
                cpu_features: CpuFeatures::default(),
            })
            .map_err(|e| format!("new_vcpu: {e:?}"))?;

        struct Guard<'a> {
            host: &'a LinuxHost,
            platform: &'a SeccompTrapPlatform,
            space: SpaceId,
            vcpu: VcpuId,
            vmas: Vec<BaselineVma>,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let _ = self.platform.destroy_vcpu(self.vcpu);
                let _ = self.platform.destroy_address_space(self.space);
                for v in self.vmas.drain(..) {
                    let _ = self.host.release_region(v.region.id);
                }
            }
        }
        let mut g = Guard {
            host: &host,
            platform: &platform,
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
                .map_err(|e| format!("alloc_backing: {e:?}"))?;
            // SAFETY: Valid host backing.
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
            platform
                .map(
                    space,
                    GuestRange::new(va_start, map_len as u64),
                    MapSource::Extents(ExtentRun {
                        region: region.id,
                        offset: 0,
                        len: map_len as u64,
                    }),
                    prot,
                )
                .map_err(|e| format!("map ELF: {e:?}"))?;
            g.vmas.push(BaselineVma {
                start: va_start,
                len: map_len as u64,
                prot,
                region,
            });
        }

        let stack_len = (K3_GUEST_STACK_PAGES * PAGE_U64) as usize;
        let stack_base = K3_GUEST_STACK_TOP - stack_len as u64;
        let stack_reg = host
            .alloc_backing(stack_len)
            .map_err(|e| format!("stack alloc: {e:?}"))?;
        let sp = populate_stack(stack_reg.base as *mut u8, stack_len, stack_base, argv);
        platform
            .map(
                space,
                GuestRange::new(stack_base, stack_len as u64),
                MapSource::Extents(ExtentRun {
                    region: stack_reg.id,
                    offset: 0,
                    len: stack_len as u64,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .map_err(|e| format!("map stack: {e:?}"))?;
        g.vmas.push(BaselineVma {
            start: stack_base,
            len: stack_len as u64,
            prot: Prot::READ.union(Prot::WRITE),
            region: stack_reg,
        });

        let mut regs = X86_64::init_user_regs(entry, sp);
        let mut stdout = Vec::new();
        loop {
            match platform
                .run(vcpu, space, &mut regs)
                .map_err(|e| format!("systrap run: {e:?}"))?
            {
                Exit::Kicked => continue,
                Exit::Syscall => match regs.orig_rax {
                    SYS_GETPID => regs.rax = 4242,
                    SYS_CLOCK_GETTIME => {
                        let ns = host.monotonic_nanos();
                        let dst = base_slice_mut(&mut g.vmas, regs.rsi, 16)
                            .ok_or_else(|| "EFAULT clock_gettime".to_owned())?;
                        dst[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
                        dst[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_le_bytes());
                        regs.rax = 0;
                    }
                    SYS_WRITE => {
                        let len = regs.rdx as usize;
                        let src = base_slice(&g.vmas, regs.rsi, len)
                            .ok_or_else(|| "EFAULT write".to_owned())?;
                        stdout.extend_from_slice(src);
                        regs.rax = len as u64;
                    }
                    SYS_EXIT_GROUP => {
                        if regs.rdi != 0 {
                            return Err(format!("guest exited {}", regs.rdi));
                        }
                        return Ok(String::from_utf8_lossy(&stdout).into_owned());
                    }
                    other => return Err(format!("unexpected syscall {other}")),
                },
                Exit::Fault { addr, access } => {
                    let _ = access == Access::WRITE;
                    return Err(format!("unexpected fault at 0x{addr:x}"));
                }
                other => return Err(format!("unexpected exit {other:?}")),
            }
        }
    }

    fn populate_stack(stack_ptr: *mut u8, stack_len: usize, stack_base: u64, argv: &[&str]) -> u64 {
        // SAFETY: Caller provides writable owned stack buffer of `stack_len` bytes.
        unsafe {
            core::ptr::write_bytes(stack_ptr, 0, stack_len);
        }
        let mut cursor = stack_len;
        let mut str_vas = Vec::with_capacity(argv.len());
        for arg in argv.iter().rev() {
            let bytes = arg.as_bytes();
            cursor -= bytes.len() + 1;
            // SAFETY: Within owned stack buffer.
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
                    stack_ptr.add(cursor + i * 8),
                    8,
                );
            }
        }
        let sp = stack_base + cursor as u64;
        assert_eq!(sp % 16, 0);
        sp
    }

    // -----------------------------------------------------------------------
    // 2. K3 Syscall-Site Binary Patching (Isolated Seccomp Stub Process)
    // -----------------------------------------------------------------------

    #[repr(C, align(64))]
    struct K3Shm {
        // Cache line 0 (+0x00)
        state: AtomicU32,
        _pad0: [u32; 15],
        // Cache line 1 (+0x40)
        exit_kind: u32,
        patch_pending: u32,
        patch_site_va: u64,
        patch_len: u64,
        patch_slot_va: u64,
        patch_slot_len: u64,
        patch_resume_va: u64,
        _pad1: [u64; 2],
        // Cache line 2 (+0x80): syscall regs
        rax: u64,
        rdi: u64,
        rsi: u64,
        rdx: u64,
        r10: u64,
        r8: u64,
        r9: u64,
        rip: u64,
        // Cache line 3 (+0xC0)
        rsp: u64,
        _pad3: [u64; 7],
        // +0x100: patch payloads
        patch_site_bytes: [u8; 16],
        patch_slot_bytes: [u8; 64],
    }

    const K3_SHM_OFF_STATE: u64 = 0x00;
    const K3_SHM_OFF_EXIT_KIND: u64 = 0x40;
    const K3_SHM_OFF_RAX: u64 = 0x80;
    const K3_SHM_OFF_RDI: u64 = 0x88;
    const K3_SHM_OFF_RSI: u64 = 0x90;
    const K3_SHM_OFF_RDX: u64 = 0x98;
    const K3_SHM_OFF_R10: u64 = 0xA0;
    const K3_SHM_OFF_R8: u64 = 0xA8;
    const K3_SHM_OFF_R9: u64 = 0xB0;
    const K3_SHM_OFF_RIP: u64 = 0xB8;
    const K3_SHM_OFF_RSP: u64 = 0xC0;

    /// Emit pure userspace RIP-relative `common_usertrap` at `K3_CODE_VA`:
    /// zero stack touches, zero red-zone clobber, zero clobbered argument/callee-saved regs,
    /// zero `SIGSYS` / `rt_sigreturn` / host syscalls on hot patched sites.
    fn emit_k3_common_usertrap() -> Vec<u8> {
        let mut code = Vec::with_capacity(256);
        let emit_rip_store_r64 = |buf: &mut Vec<u8>, rex: u8, modrm: u8, shm_off: u64| {
            let cur = K3_CODE_VA + buf.len() as u64;
            let disp = ((K3_SHM_VA + shm_off) as i64 - (cur + 7) as i64) as i32;
            buf.extend_from_slice(&[rex, 0x89, modrm]);
            buf.extend_from_slice(&disp.to_le_bytes());
        };
        // Store syscall args & next_rip (`rcx`) & `rsp` into `K3Shm`.
        emit_rip_store_r64(&mut code, 0x48, 0x05, K3_SHM_OFF_RAX); // mov [rip+...], rax
        emit_rip_store_r64(&mut code, 0x48, 0x3d, K3_SHM_OFF_RDI); // mov [rip+...], rdi
        emit_rip_store_r64(&mut code, 0x48, 0x35, K3_SHM_OFF_RSI); // mov [rip+...], rsi
        emit_rip_store_r64(&mut code, 0x48, 0x15, K3_SHM_OFF_RDX); // mov [rip+...], rdx
        emit_rip_store_r64(&mut code, 0x4c, 0x15, K3_SHM_OFF_R10); // mov [rip+...], r10
        emit_rip_store_r64(&mut code, 0x4c, 0x05, K3_SHM_OFF_R8); // mov [rip+...], r8
        emit_rip_store_r64(&mut code, 0x4c, 0x0d, K3_SHM_OFF_R9); // mov [rip+...], r9
        emit_rip_store_r64(&mut code, 0x48, 0x0d, K3_SHM_OFF_RIP); // mov [rip+...], rcx
        emit_rip_store_r64(&mut code, 0x48, 0x25, K3_SHM_OFF_RSP); // mov [rip+...], rsp

        // `mov dword ptr [rip + shm_exit_kind], EXIT_PATCHED (2)` (10 bytes: `c7 05 disp32 imm32`)
        {
            let cur = K3_CODE_VA + code.len() as u64;
            let disp = ((K3_SHM_VA + K3_SHM_OFF_EXIT_KIND) as i64 - (cur + 10) as i64) as i32;
            code.extend_from_slice(&[0xc7, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
            code.extend_from_slice(&EXIT_PATCHED.to_le_bytes());
        }
        // Release store: `mov dword ptr [rip + shm_state], STATE_STUB_EXIT (4)`
        {
            let cur = K3_CODE_VA + code.len() as u64;
            let disp = ((K3_SHM_VA + K3_SHM_OFF_STATE) as i64 - (cur + 10) as i64) as i32;
            code.extend_from_slice(&[0xc7, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
            code.extend_from_slice(&STATE_STUB_EXIT.to_le_bytes());
        }
        // Spin waiting for warden to publish `STATE_WARDEN_CMD (2)`:
        let spin_off = code.len();
        code.extend_from_slice(&[0xf3, 0x90]); // pause
        {
            // `mov eax, dword ptr [rip + shm_state]` (6 bytes: `8b 05 disp32`)
            let cur = K3_CODE_VA + code.len() as u64;
            let disp = ((K3_SHM_VA + K3_SHM_OFF_STATE) as i64 - (cur + 6) as i64) as i32;
            code.extend_from_slice(&[0x8b, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
        }
        code.extend_from_slice(&[0x83, 0xf8, STATE_WARDEN_CMD as u8]); // cmp eax, 2
        let rel_spin = (spin_off as isize) - ((code.len() + 2) as isize);
        code.extend_from_slice(&[0x75, rel_spin as i8 as u8]); // jne spin

        // Load return value `mov rax, [rip + shm_rax]` (7 bytes: `48 8b 05 disp32`)
        {
            let cur = K3_CODE_VA + code.len() as u64;
            let disp = ((K3_SHM_VA + K3_SHM_OFF_RAX) as i64 - (cur + 7) as i64) as i32;
            code.extend_from_slice(&[0x48, 0x8b, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
        }
        // Publish `STATE_STUB_RUNNING (3)`
        {
            let cur = K3_CODE_VA + code.len() as u64;
            let disp = ((K3_SHM_VA + K3_SHM_OFF_STATE) as i64 - (cur + 10) as i64) as i32;
            code.extend_from_slice(&[0xc7, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
            code.extend_from_slice(&STATE_STUB_RUNNING.to_le_bytes());
        }
        // Jump straight to per-site `slot_resume` (`jmp r11`, 3 bytes: `41 ff e3`)!
        code.extend_from_slice(&[0x41, 0xff, 0xe3]);
        code
    }

    #[unsafe(naked)]
    extern "C" fn stub_sigreturn_restorer() {
        naked_asm!("mov eax, 15", "syscall");
    }

    extern "C" fn k3_stub_sigsys_handler(_sig: c_int, _info: *mut c_void, uctx_raw: *mut c_void) {
        let shm = K3_SHM_VA as *mut K3Shm;
        let uc = uctx_raw as usize;
        // SAFETY: Valid `ucontext_t` passed by Linux kernel + `K3_SHM_VA` mapped RW in stub.
        unsafe {
            let read_uc = |off: usize| core::ptr::read_unaligned((uc + off) as *const u64);
            let write_uc = |off: usize, val: u64| {
                core::ptr::write_unaligned((uc + off) as *mut u64, val);
            };
            core::ptr::write_volatile(&mut (*shm).rax, read_uc(UC_RAX));
            core::ptr::write_volatile(&mut (*shm).rdi, read_uc(UC_RDI));
            core::ptr::write_volatile(&mut (*shm).rsi, read_uc(UC_RSI));
            core::ptr::write_volatile(&mut (*shm).rdx, read_uc(UC_RDX));
            core::ptr::write_volatile(&mut (*shm).r10, read_uc(UC_R10));
            core::ptr::write_volatile(&mut (*shm).r8, read_uc(UC_R8));
            core::ptr::write_volatile(&mut (*shm).r9, read_uc(UC_R9));
            core::ptr::write_volatile(&mut (*shm).rip, read_uc(UC_RIP));
            core::ptr::write_volatile(&mut (*shm).rsp, read_uc(UC_RSP));
            core::ptr::write_volatile(&mut (*shm).exit_kind, EXIT_SIGSYS);
            (*shm).state.store(STATE_STUB_EXIT, Ordering::Release);

            loop {
                let st = (*shm).state.load(Ordering::Acquire);
                if st == STATE_WARDEN_CMD {
                    break;
                }
                if st == STATE_STUB_DEAD {
                    syscall(SYS_EXIT_GROUP as c_long, 0i64);
                }
                core::hint::spin_loop();
            }

            // Apply warden-directed hot-site binary patch on stub-private `MAP_PRIVATE` CoW text!
            if core::ptr::read_volatile(&(*shm).patch_pending) != 0 {
                let slot_va = core::ptr::read_volatile(&(*shm).patch_slot_va);
                let slot_len = (core::ptr::read_volatile(&(*shm).patch_slot_len) as usize).min(64);
                let site_va = core::ptr::read_volatile(&(*shm).patch_site_va);
                let site_len = (core::ptr::read_volatile(&(*shm).patch_len) as usize).min(16);

                let _ = syscall(
                    SYS_MPROTECT,
                    K3_SLOTS_VA as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_WRITE) as c_long,
                );
                core::ptr::copy_nonoverlapping(
                    (*shm).patch_slot_bytes.as_ptr(),
                    slot_va as *mut u8,
                    slot_len,
                );
                let _ = syscall(
                    SYS_MPROTECT,
                    K3_SLOTS_VA as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_EXEC) as c_long,
                );

                let page_va = site_va & !0xfffu64;
                let _ = syscall(
                    SYS_MPROTECT,
                    page_va as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_WRITE) as c_long,
                );
                core::ptr::copy_nonoverlapping(
                    (*shm).patch_site_bytes.as_ptr(),
                    site_va as *mut u8,
                    site_len,
                );
                let _ = syscall(
                    SYS_MPROTECT,
                    page_va as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_EXEC) as c_long,
                );

                // Crucial: we just overwrote `[site_va .. site_va + site_len)`, which includes
                // the original `ucontext.rip == site_va + 2`! Redirect `rt_sigreturn` to
                // `patch_resume_va` (`slot_resume`) so it runs the relocated post-syscall
                // instruction cleanly instead of landing mid-instruction inside `e9 <rel32>`.
                let resume_va = core::ptr::read_volatile(&(*shm).patch_resume_va);
                write_uc(UC_RIP, resume_va);
                core::ptr::write_volatile(&mut (*shm).patch_pending, 0);
            }

            let ret = core::ptr::read_volatile(&(*shm).rax);
            write_uc(UC_RAX, ret);
            (*shm).state.store(STATE_STUB_RUNNING, Ordering::Release);
        }
    }

    fn create_memfd(name: &[u8], len: usize) -> Result<OwnedFd, String> {
        // SAFETY: Valid NUL-terminated name, `flags = MFD_CLOEXEC (1)`.
        let raw = unsafe { syscall(SYS_MEMFD_CREATE, name.as_ptr().cast::<c_char>(), 1i64) };
        if raw < 0 {
            return Err(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: Fresh fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as c_int) };
        // SAFETY: Resize memfd.
        if unsafe { syscall(SYS_FTRUNCATE, fd.as_raw_fd() as c_long, len as c_long) } < 0 {
            return Err(format!(
                "ftruncate({len}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(fd)
    }

    struct RawMmapGuard {
        ptr: *mut c_void,
        len: usize,
    }

    impl Drop for RawMmapGuard {
        fn drop(&mut self) {
            if self.ptr != MAP_FAILED && !self.ptr.is_null() {
                // SAFETY: Owned mapping.
                unsafe {
                    let _ = munmap(self.ptr, self.len);
                }
            }
        }
    }

    struct StubPidGuard(c_int);

    impl Drop for StubPidGuard {
        fn drop(&mut self) {
            if self.0 > 0 {
                // SAFETY: Reap tracked forked stub child PID explicitly (never by name).
                unsafe {
                    let _ = syscall(SYS_KILL, self.0 as c_long, SIGKILL as c_long);
                    let mut st: c_int = 0;
                    let _ = syscall(
                        SYS_WAIT4,
                        self.0 as c_long,
                        &mut st as *mut c_int,
                        0i64,
                        0i64,
                    );
                }
                self.0 = 0;
            }
        }
    }

    struct K3PatchedResult {
        stdout: String,
        sigsys_traps: u64,
        patched_syscalls: u64,
        patched_sites: usize,
        backing_cow_verified: bool,
        host_wall_ns: u64,
    }

    fn run_k3_patched_guest(elf: &[u8], argv: &[&str]) -> Result<K3PatchedResult, String> {
        let host = LinuxHost::new();

        // 1. Shared `K3Shm` memfd mapped in BOTH warden and isolated stub process.
        let shm_fd = create_memfd(b"rvisor-k3-shm\0", PAGE)?;
        // SAFETY: Map `K3Shm` RW in warden.
        let warden_shm_raw = unsafe {
            mmap(
                core::ptr::null_mut(),
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                shm_fd.as_raw_fd(),
                0,
            )
        };
        if warden_shm_raw == MAP_FAILED {
            return Err("mmap warden shm failed".into());
        }
        let _warden_shm_guard = RawMmapGuard {
            ptr: warden_shm_raw,
            len: PAGE,
        };
        let shm = warden_shm_raw as *mut K3Shm;
        // SAFETY: Zero-initialize fresh shm page.
        unsafe {
            core::ptr::write_bytes(warden_shm_raw.cast::<u8>(), 0, PAGE);
        }

        // 2. Load ELF segments into backing memfds:
        //    - Executable `.text` segments are mapped `MAP_PRIVATE` in the stub so binary
        //      patching triggers stub-private CoW without EVER mutating the warden's backing memfd!
        //    - Writable `.data`/stack segments are mapped `MAP_SHARED` so warden reads/writes guest buffers.
        let entry = read_u64_le(elf, 24);
        let phoff = read_u64_le(elf, 32) as usize;
        let phentsize = read_u16_le(elf, 54) as usize;
        let phnum = read_u16_le(elf, 56) as usize;

        struct SegSpec {
            va: u64,
            len: usize,
            prot: c_int,
            is_exec: bool,
            fd: OwnedFd,
            warden_map: RawMmapGuard,
            original_copy: Vec<u8>,
        }
        let mut segs: Vec<SegSpec> = Vec::new();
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
            let va = p_vaddr & !0xfff;
            let page_off = (p_vaddr - va) as usize;
            let len = (page_off + p_memsz + PAGE - 1) & !(PAGE - 1);
            let fd = create_memfd(b"rvisor-k3-seg\0", len)?;
            // SAFETY: Map segment RW in warden for initialization & CoW verification.
            let ptr = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == MAP_FAILED {
                return Err("mmap seg in warden failed".into());
            }
            // SAFETY: Populate backing memfd with ELF segment contents.
            let original_copy = unsafe {
                let dst = ptr.cast::<u8>();
                core::ptr::write_bytes(dst, 0, len);
                if p_filesz > 0 {
                    core::ptr::copy_nonoverlapping(
                        elf.as_ptr().add(p_offset),
                        dst.add(page_off),
                        p_filesz,
                    );
                }
                core::slice::from_raw_parts(dst, len).to_vec()
            };
            let mut prot = 0;
            if (p_flags & PF_R) != 0 {
                prot |= PROT_READ;
            }
            if (p_flags & PF_W) != 0 {
                prot |= PROT_WRITE;
            }
            if (p_flags & PF_X) != 0 {
                prot |= PROT_EXEC;
            }
            segs.push(SegSpec {
                va,
                len,
                prot,
                is_exec: (p_flags & PF_X) != 0,
                fd,
                warden_map: RawMmapGuard { ptr, len },
                original_copy,
            });
        }

        // Stack memfd (MAP_SHARED so warden handles `clock_gettime` & `write` stack buffers).
        let stack_len = (K3_GUEST_STACK_PAGES * PAGE_U64) as usize;
        let stack_base = K3_GUEST_STACK_TOP - stack_len as u64;
        let stack_fd = create_memfd(b"rvisor-k3-stk\0", stack_len)?;
        // SAFETY: Map stack RW in warden.
        let stack_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                stack_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                stack_fd.as_raw_fd(),
                0,
            )
        };
        if stack_ptr == MAP_FAILED {
            return Err("mmap stack failed".into());
        }
        let _stack_guard = RawMmapGuard {
            ptr: stack_ptr,
            len: stack_len,
        };
        let initial_rsp = populate_stack(stack_ptr.cast::<u8>(), stack_len, stack_base, argv);
        let tramp_code = emit_k3_common_usertrap();

        // 3. Fork isolated seccomp stub child process (separate OS PID + address space!).
        // SAFETY: Child immediately maps low guest regions, installs seccomp BPF filter, and jumps to guest.
        let pid = unsafe { syscall(SYS_FORK) } as c_int;
        if pid < 0 {
            return Err(format!("fork failed: {}", std::io::Error::last_os_error()));
        }
        if pid == 0 {
            // --- ISOLATED STUB CHILD PROCESS ---
            // SAFETY: Child owns its own fresh address space; low addresses 0x40_0000..0x90_0000 are free.
            unsafe {
                // Map `K3Shm` at fixed `K3_SHM_VA`.
                let p_shm = mmap(
                    K3_SHM_VA as *mut c_void,
                    PAGE,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED | MAP_FIXED_NOREPLACE,
                    shm_fd.as_raw_fd(),
                    0,
                );
                if p_shm == MAP_FAILED {
                    syscall(SYS_EXIT_GROUP as c_long, 10i64);
                }
                // Map `common_usertrap` at `K3_CODE_VA` (RW -> write -> RX).
                let p_code = mmap(
                    K3_CODE_VA as *mut c_void,
                    PAGE,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                );
                if p_code == MAP_FAILED {
                    syscall(SYS_EXIT_GROUP as c_long, 11i64);
                }
                core::ptr::copy_nonoverlapping(
                    tramp_code.as_ptr(),
                    p_code.cast::<u8>(),
                    tramp_code.len(),
                );
                if syscall(
                    SYS_MPROTECT,
                    K3_CODE_VA as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_EXEC) as c_long,
                ) != 0
                {
                    syscall(SYS_EXIT_GROUP as c_long, 12i64);
                }
                // Map per-site trampoline slots page at `K3_SLOTS_VA` (RX).
                let p_slots = mmap(
                    K3_SLOTS_VA as *mut c_void,
                    PAGE,
                    PROT_READ | PROT_EXEC,
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                );
                if p_slots == MAP_FAILED {
                    syscall(SYS_EXIT_GROUP as c_long, 13i64);
                }
                // Map guest ELF segments (`MAP_PRIVATE` for exec `.text` so patches CoW privately!).
                for s in &segs {
                    let flags = if s.is_exec {
                        MAP_PRIVATE | MAP_FIXED_NOREPLACE
                    } else {
                        MAP_SHARED | MAP_FIXED_NOREPLACE
                    };
                    let p = mmap(
                        s.va as *mut c_void,
                        s.len,
                        s.prot,
                        flags,
                        s.fd.as_raw_fd(),
                        0,
                    );
                    if p == MAP_FAILED {
                        syscall(SYS_EXIT_GROUP as c_long, 14i64);
                    }
                }
                // Map guest stack.
                let p_stk = mmap(
                    stack_base as *mut c_void,
                    stack_len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED | MAP_FIXED_NOREPLACE,
                    stack_fd.as_raw_fd(),
                    0,
                );
                if p_stk == MAP_FAILED {
                    syscall(SYS_EXIT_GROUP as c_long, 15i64);
                }

                // Install `SIGSYS` handler for unpatched guest syscalls & hot-site patching.
                let act = KernelSigAction {
                    handler: k3_stub_sigsys_handler as *const () as usize,
                    flags: SA_SIGINFO | SA_RESTORER,
                    restorer: stub_sigreturn_restorer as *const () as usize,
                    mask: 0,
                };
                if syscall(
                    SYS_RT_SIGACTION,
                    SIGSYS as c_long,
                    &act as *const KernelSigAction as c_long,
                    0i64,
                    SIGSET_SIZE as c_long,
                ) != 0
                {
                    syscall(SYS_EXIT_GROUP as c_long, 16i64);
                }

                // Install real `SECCOMP_RET_TRAP` BPF filter:
                // - Reject non-x86-64 ABI syscalls (32-bit `int 0x80` / x32) with `SECCOMP_RET_KILL_PROCESS`.
                // - If IP_HI == 0 (guest VA < 4 GiB): ALWAYS `SECCOMP_RET_TRAP` (`SIGSYS`).
                // - If IP_HI >= 1 (trusted stub runtime at PIE 0x55xx..): allow ONLY
                //   `SYS_rt_sigreturn`, `SYS_mprotect`, and `SYS_exit_group`.
                let filter_exact: [SockFilter; 11] = [
                    // 0: load arch
                    SockFilter {
                        code: BPF_LD_W_ABS,
                        jt: 0,
                        jf: 0,
                        k: OFF_SECCOMP_ARCH,
                    },
                    // 1: if arch == AUDIT_ARCH_X86_64 -> 2, else -> 10 (KILL_PROCESS)
                    SockFilter {
                        code: BPF_JMP_JEQ_K,
                        jt: 0,
                        jf: 8,
                        k: AUDIT_ARCH_X86_64,
                    },
                    // 2: load IP_HI
                    SockFilter {
                        code: BPF_LD_W_ABS,
                        jt: 0,
                        jf: 0,
                        k: OFF_SECCOMP_IP_HI,
                    },
                    // 3: if IP_HI >= 1 -> 4, else -> 9 (TRAP)
                    SockFilter {
                        code: BPF_JMP_JGE_K,
                        jt: 0,
                        jf: 5,
                        k: 1,
                    },
                    // 4: load nr
                    SockFilter {
                        code: BPF_LD_W_ABS,
                        jt: 0,
                        jf: 0,
                        k: OFF_SECCOMP_NR,
                    },
                    // 5: nr == rt_sigreturn -> 8 (ALLOW)
                    SockFilter {
                        code: BPF_JMP_JEQ_K,
                        jt: 2,
                        jf: 0,
                        k: SYS_RT_SIGRETURN as u32,
                    },
                    // 6: nr == mprotect -> 8 (ALLOW)
                    SockFilter {
                        code: BPF_JMP_JEQ_K,
                        jt: 1,
                        jf: 0,
                        k: SYS_MPROTECT as u32,
                    },
                    // 7: nr == exit_group -> 8 (ALLOW), else -> 9 (TRAP)
                    SockFilter {
                        code: BPF_JMP_JEQ_K,
                        jt: 0,
                        jf: 1,
                        k: SYS_EXIT_GROUP as u32,
                    },
                    // 8: ALLOW
                    SockFilter {
                        code: BPF_RET_K,
                        jt: 0,
                        jf: 0,
                        k: SECCOMP_RET_ALLOW,
                    },
                    // 9: TRAP (guest syscalls)
                    SockFilter {
                        code: BPF_RET_K,
                        jt: 0,
                        jf: 0,
                        k: SECCOMP_RET_TRAP,
                    },
                    // 10: KILL_PROCESS (wrong ABI arch)
                    SockFilter {
                        code: BPF_RET_K,
                        jt: 0,
                        jf: 0,
                        k: SECCOMP_RET_KILL_PROCESS,
                    },
                ];
                if syscall(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1i64, 0i64, 0i64, 0i64) != 0 {
                    syscall(SYS_EXIT_GROUP as c_long, 17i64);
                }
                let prog = SockFprog {
                    len: filter_exact.len() as u16,
                    filter: filter_exact.as_ptr(),
                };
                if syscall(
                    SYS_SECCOMP,
                    SECCOMP_SET_MODE_FILTER,
                    0i64,
                    &prog as *const SockFprog as c_long,
                ) != 0
                {
                    syscall(SYS_EXIT_GROUP as c_long, 18i64);
                }

                // Handshake ready & jump straight into guest `_start` (`entry`, `initial_rsp`).
                let stub_shm = K3_SHM_VA as *mut K3Shm;
                (*stub_shm).state.store(STATE_STUB_READY, Ordering::Release);
                while (*stub_shm).state.load(Ordering::Acquire) != STATE_STUB_RUNNING {
                    core::hint::spin_loop();
                }
                asm!(
                    "mov rsp, r13",
                    "xor rax, rax",
                    "xor rbx, rbx",
                    "xor rcx, rcx",
                    "xor rdx, rdx",
                    "xor rsi, rsi",
                    "xor rdi, rdi",
                    "xor rbp, rbp",
                    "xor r8, r8",
                    "xor r9, r9",
                    "xor r10, r10",
                    "xor r11, r11",
                    "xor r13, r13",
                    "jmp r12",
                    in("r13") initial_rsp,
                    in("r12") entry,
                    options(noreturn)
                );
            }
        }

        // --- WARDEN PARENT PROCESS ---
        let mut child_guard = StubPidGuard(pid);
        let boot_deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: `shm` is valid owned shared mapping.
        while unsafe { (*shm).state.load(Ordering::Acquire) } != STATE_STUB_READY {
            if Instant::now() >= boot_deadline {
                return Err("K3 patched stub timed out during boot".into());
            }
            core::hint::spin_loop();
        }
        // Release stub into guest code!
        let wall_start = Instant::now();
        // SAFETY: Valid shared page.
        unsafe {
            (*shm).state.store(STATE_STUB_RUNNING, Ordering::Release);
        }

        let read_guest_vec = |va: u64, len: usize| -> Option<Vec<u8>> {
            let end = va.checked_add(len as u64)?;
            if va >= stack_base && end <= stack_base + stack_len as u64 {
                let off = (va - stack_base) as usize;
                let mut out = vec![0u8; len];
                // SAFETY: Valid warden stack mapping; stub is stopped at `STATE_STUB_EXIT`.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        stack_ptr.cast::<u8>().add(off),
                        out.as_mut_ptr(),
                        len,
                    );
                }
                return Some(out);
            }
            for s in &segs {
                if va >= s.va && end <= s.va + s.len as u64 {
                    let off = (va - s.va) as usize;
                    let mut out = vec![0u8; len];
                    // SAFETY: Valid warden segment mapping; stub is stopped at `STATE_STUB_EXIT`.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            s.warden_map.ptr.cast::<u8>().add(off),
                            out.as_mut_ptr(),
                            len,
                        );
                    }
                    return Some(out);
                }
            }
            None
        };

        let write_guest_u64s = |va: u64, v0: u64, v1: u64| -> bool {
            let Some(end) = va.checked_add(16) else {
                return false;
            };
            if va >= stack_base && end <= stack_base + stack_len as u64 {
                let off = (va - stack_base) as usize;
                // SAFETY: Valid writable warden stack mapping.
                unsafe {
                    let dst = stack_ptr.cast::<u8>().add(off);
                    core::ptr::copy_nonoverlapping(v0.to_le_bytes().as_ptr(), dst, 8);
                    core::ptr::copy_nonoverlapping(v1.to_le_bytes().as_ptr(), dst.add(8), 8);
                }
                return true;
            }
            for s in &segs {
                if !s.is_exec && va >= s.va && end <= s.va + s.len as u64 {
                    let off = (va - s.va) as usize;
                    // SAFETY: Valid writable segment mapping.
                    unsafe {
                        let dst = s.warden_map.ptr.cast::<u8>().add(off);
                        core::ptr::copy_nonoverlapping(v0.to_le_bytes().as_ptr(), dst, 8);
                        core::ptr::copy_nonoverlapping(v1.to_le_bytes().as_ptr(), dst.add(8), 8);
                    }
                    return true;
                }
            }
            false
        };

        let mut stdout = Vec::new();
        let mut hit_counts: HashMap<u64, u64> = HashMap::new();
        let mut next_slot_idx: u64 = 0;
        let mut sigsys_traps: u64 = 0;
        let mut patched_syscalls: u64 = 0;

        let run_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            // Spin waiting for `STATE_STUB_EXIT` from either `SIGSYS` or `common_usertrap`!
            let mut spins = 0u32;
            // SAFETY: Valid `K3Shm`.
            while unsafe { (*shm).state.load(Ordering::Acquire) } != STATE_STUB_EXIT {
                spins = spins.wrapping_add(1);
                if spins.is_multiple_of(4096) && Instant::now() >= run_deadline {
                    return Err("K3 patched stub timed out while running guest".into());
                }
                core::hint::spin_loop();
            }

            // SAFETY: Stub published syscall regs before Release store to `STATE_STUB_EXIT`.
            let (kind, nr, a0, a1, a2, rip) = unsafe {
                (
                    core::ptr::read_volatile(&(*shm).exit_kind),
                    core::ptr::read_volatile(&(*shm).rax),
                    core::ptr::read_volatile(&(*shm).rdi),
                    core::ptr::read_volatile(&(*shm).rsi),
                    core::ptr::read_volatile(&(*shm).rdx),
                    core::ptr::read_volatile(&(*shm).rip),
                )
            };
            if kind == EXIT_SIGSYS {
                sigsys_traps += 1;
            } else {
                patched_syscalls += 1;
            }

            let ret: i64 = match nr {
                SYS_GETPID => 4242,
                SYS_CLOCK_GETTIME => {
                    let ns = host.monotonic_nanos();
                    if (a1 & 7) == 0 && write_guest_u64s(a1, ns / 1_000_000_000, ns % 1_000_000_000)
                    {
                        0
                    } else {
                        -14
                    }
                }
                SYS_WRITE => {
                    let len = a2 as usize;
                    if let Some(bytes) = read_guest_vec(a1, len) {
                        stdout.extend_from_slice(&bytes);
                        len as i64
                    } else {
                        -14
                    }
                }
                SYS_EXIT_GROUP => {
                    // Tell stub to exit cleanly and reap it!
                    // SAFETY: Valid `K3Shm`.
                    unsafe {
                        (*shm).state.store(STATE_STUB_DEAD, Ordering::Release);
                    }
                    let mut st: c_int = 0;
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        // SAFETY: Non-blocking wait (`WNOHANG = 1`) for the tracked child PID.
                        let r = unsafe {
                            syscall(
                                SYS_WAIT4,
                                child_guard.0 as c_long,
                                &mut st as *mut c_int,
                                1i64,
                                0i64,
                            )
                        };
                        if r == child_guard.0 as c_long {
                            child_guard.0 = 0;
                            break;
                        }
                        if r < 0 || Instant::now() >= deadline {
                            // `child_guard`'s Drop sends SIGKILL and reaps.
                            return Err("K3 patched stub did not exit within 5 s".to_string());
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    if a0 != 0 {
                        return Err(format!("K3 patched guest exited with code {a0}"));
                    }
                    break;
                }
                other => {
                    return Err(format!(
                        "K3 patched unexpected syscall {other} (kind={kind}, rip=0x{rip:x}, a0=0x{a0:x}, sigsys={sigsys_traps}, patched={patched_syscalls})"
                    ));
                }
            };

            // On a hot unpatched `SIGSYS` site, decode the post-syscall instruction and patch it!
            if kind == EXIT_SIGSYS && rip >= 2 && next_slot_idx < 64 {
                let syscall_va = rip - 2;
                let hits = hit_counts.entry(syscall_va).or_insert(0);
                *hits += 1;
                if *hits == HOT_PATCH_THRESHOLD {
                    let page_rem = (PAGE_U64 - (rip & 0xfff)) as usize;
                    if let Some(site_window) = read_guest_vec(syscall_va, 2 + page_rem.min(15))
                        && site_window[0] == 0x0f
                        && site_window[1] == 0x05
                        && let Some(post_len) = decode_relocatable_post_syscall(&site_window[2..])
                    {
                        let total_len = 2 + post_len;
                        let slot_va = K3_SLOTS_VA + next_slot_idx * 64;
                        let resume_va = rip + post_len as u64;
                        if let (Some(slot_code), Some(patch_bytes)) = (
                            build_forward_micro_stub(
                                slot_va,
                                rip,
                                K3_CODE_VA,
                                &site_window[2..2 + post_len],
                                resume_va,
                                None,
                            ),
                            build_jmp_rel32_patch(syscall_va, slot_va, total_len),
                        ) {
                            // SAFETY: Publish patch descriptor before `STATE_WARDEN_CMD`.
                            unsafe {
                                core::ptr::write_volatile(&mut (*shm).patch_site_va, syscall_va);
                                core::ptr::write_volatile(&mut (*shm).patch_len, total_len as u64);
                                core::ptr::write_volatile(&mut (*shm).patch_slot_va, slot_va);
                                core::ptr::write_volatile(
                                    &mut (*shm).patch_slot_len,
                                    slot_code.len() as u64,
                                );
                                // `slot_resume` sits at `slot_va + 22` (10B mov rcx + 7B lea r11 + 5B jmp).
                                core::ptr::write_volatile(
                                    &mut (*shm).patch_resume_va,
                                    slot_va + 22,
                                );
                                core::ptr::copy_nonoverlapping(
                                    patch_bytes.as_ptr(),
                                    (*shm).patch_site_bytes.as_mut_ptr(),
                                    patch_bytes.len(),
                                );
                                core::ptr::copy_nonoverlapping(
                                    slot_code.as_ptr(),
                                    (*shm).patch_slot_bytes.as_mut_ptr(),
                                    slot_code.len(),
                                );
                                core::ptr::write_volatile(&mut (*shm).patch_pending, 1);
                            }
                            next_slot_idx += 1;
                        }
                    }
                }
            }

            // Publish return value and release stub!
            // SAFETY: Valid `K3Shm`.
            unsafe {
                core::ptr::write_volatile(&mut (*shm).rax, ret as u64);
                (*shm).state.store(STATE_WARDEN_CMD, Ordering::Release);
            }
        }

        let host_wall_ns = wall_start.elapsed().as_nanos() as u64;
        // Verify `MAP_PRIVATE` CoW isolation (`B:F7.2`): shared backing `memfd`s MUST remain
        // 100% byte-for-byte identical to the original unpatched ELF segments!
        let mut backing_cow_verified = true;
        for s in &segs {
            if s.is_exec {
                // SAFETY: Valid warden mapping of the backing memfd.
                let cur =
                    unsafe { core::slice::from_raw_parts(s.warden_map.ptr.cast::<u8>(), s.len) };
                if cur != s.original_copy.as_slice() {
                    backing_cow_verified = false;
                }
            }
        }
        assert!(
            backing_cow_verified,
            "K3 patching mutated shared backing memfd (violating MAP_PRIVATE CoW / B:F7.2)!"
        );

        Ok(K3PatchedResult {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            sigsys_traps,
            patched_syscalls,
            patched_sites: next_slot_idx as usize,
            backing_cow_verified,
            host_wall_ns,
        })
    }

    // -----------------------------------------------------------------------
    // 3. K4 In-Process Patched Trampoline (+ Hardware WRPKRU if OSPKE=1)
    // -----------------------------------------------------------------------

    #[repr(C)]
    struct K4State {
        host_ptr: *const LinuxHost,
        stdout_ptr: *mut Vec<u8>,
        saved_host_rsp: u64,
        exit_code: u64,
        syscall_count: u64,
        warden_pkey: i32,
        pkru_guest_mask: u32,
    }

    static K4_ACTIVE_STATE: AtomicU64 = AtomicU64::new(0);

    extern "C" fn k4_syscall_dispatch(
        nr: u64,
        a0: u64,
        a1: u64,
        a2: u64,
        _a3: u64,
        _a4: u64,
        _a5: u64,
    ) -> i64 {
        let st = K4_ACTIVE_STATE.load(Ordering::Relaxed) as *mut K4State;
        // SAFETY: Points to pinned stack `K4State` for duration of `k4_enter_guest`.
        unsafe {
            (*st).syscall_count = (*st).syscall_count.wrapping_add(1);
            match nr {
                SYS_GETPID => 4242,
                SYS_CLOCK_GETTIME => {
                    if a1 == 0 || (a1 & 7) != 0 {
                        return -14;
                    }
                    let ns = (*(*st).host_ptr).monotonic_nanos();
                    let dst = a1 as *mut i64;
                    core::ptr::write_unaligned(dst, (ns / 1_000_000_000) as i64);
                    core::ptr::write_unaligned(dst.add(1), (ns % 1_000_000_000) as i64);
                    0
                }
                SYS_WRITE => {
                    if a1 == 0 || a2 > 65_536 {
                        return -14;
                    }
                    let len = a2 as usize;
                    let slice = core::slice::from_raw_parts(a1 as *const u8, len);
                    (*(*st).stdout_ptr).extend_from_slice(slice);
                    len as i64
                }
                SYS_EXIT_GROUP => {
                    (*st).exit_code = a0;
                    k4_leave_guest((*st).saved_host_rsp);
                }
                _ => -38,
            }
        }
    }

    #[unsafe(naked)]
    extern "C" fn k4_leave_guest(_saved_rsp: u64) -> ! {
        naked_asm!(
            "mov rsp, rdi",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            "ret",
        );
    }

    #[unsafe(naked)]
    extern "C" fn k4_enter_guest(
        _entry: u64,
        _guest_sp: u64,
        _saved_rsp_out: *mut u64,
        _pkru_guest_mask: u32,
    ) {
        naked_asm!(
            "push rbx",
            "push rbp",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            "mov [rdx], rsp",
            "mov rsp, rsi",
            "mov r12, rdi",
            "test ecx, ecx",
            "jz 2f",
            "mov eax, ecx",
            "xor ecx, ecx",
            "xor edx, edx",
            "wrpkru",
            "2:",
            "mov rax, r12",
            "xor rbx, rbx",
            "xor rcx, rcx",
            "xor rdx, rdx",
            "xor rsi, rsi",
            "xor rdi, rdi",
            "xor rbp, rbp",
            "xor r8, r8",
            "xor r9, r9",
            "xor r10, r10",
            "xor r11, r11",
            "xor r12, r12",
            "jmp rax",
        );
    }

    /// Emit `k4_common_trampoline` at `K4_CODE_VA`:
    /// - Optionally runs real `WRPKRU` (`0f 01 ef`) when `pkru_guest_mask != 0` (hardware PKU host!)
    /// - Switches to a private warden stack (`K4_STACK_VA + K4_STACK_SIZE`) so guest red zone is untouched
    /// - Saves all non-clobbered guest GPRs, calls `k4_syscall_dispatch(nr, a0..a5)`, restores GPRs
    /// - Re-locks warden pkey via `WRPKRU` if enabled, then `jmp r11` -> `slot_resume`!
    fn emit_k4_common_trampoline(pkru_guest_mask: u32) -> Vec<u8> {
        let mut c = Vec::with_capacity(256);
        let warden_stack_top = (K4_STACK_VA + K4_STACK_SIZE as u64) - 64;
        // Switch from guest `rsp` to the trampoline stack (`K4_STACK_VA`, kept in pkey 0
        // while `K4State` is isolated in `warden_pkey` via `pkey_mprotect` when OSPKE=1)
        // without touching guest `rsp` (zero red-zone clobber). `rcx` is clobbered by the
        // Linux `syscall` ABI, so use it to carry guest `rsp` onto the trampoline stack.
        c.extend_from_slice(&[0x48, 0x89, 0xe1]); // mov rcx, rsp
        c.extend_from_slice(&[0x48, 0xbc]); // mov rsp, imm64
        c.extend_from_slice(&warden_stack_top.to_le_bytes());
        // Now on private warden stack (16B-aligned)! Push guest `rsp` (`rcx`), `r11` (slot_resume),
        // and all argument/caller-saved regs preserved by Linux `syscall` ABI!
        c.push(0x51); // push rcx (guest rsp)
        c.extend_from_slice(&[0x41, 0x53]); // push r11 (slot_resume)
        c.push(0x57); // push rdi
        c.push(0x56); // push rsi
        c.push(0x52); // push rdx
        c.extend_from_slice(&[0x41, 0x52]); // push r10
        c.extend_from_slice(&[0x41, 0x50]); // push r8
        c.extend_from_slice(&[0x41, 0x51]); // push r9
        // 8 pushes = 64 bytes -> RSP still 16B-aligned!
        // Save all 16 guest XMM registers (`xmm0`..`xmm15`, 256 bytes) and clear DF (`cld`)
        // so compiled Rust inside `k4_syscall_dispatch` obeys the Linux `syscall` ABI
        // (which preserves all guest SIMD registers and does not guarantee DF=0).
        c.push(0xfc); // cld
        c.extend_from_slice(&[0x48, 0x81, 0xec, 0x00, 0x01, 0x00, 0x00]); // sub rsp, 256
        for i in 0u8..16 {
            let disp = (i as u32 * 16).to_le_bytes();
            if i >= 8 {
                c.push(0x44); // REX.R
            }
            c.extend_from_slice(&[0x0f, 0x29, 0x84 | ((i & 7) << 3), 0x24]);
            c.extend_from_slice(&disp);
        }
        if pkru_guest_mask != 0 {
            c.push(0x50); // push rax (nr)
            c.push(0x52); // push rdx (align 16B)
            c.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax (PKRU = 0: allow warden pkey)
            c.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
            c.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
            c.extend_from_slice(&[0x0f, 0x01, 0xef]); // wrpkru
            c.push(0x5a); // pop rdx
            c.push(0x58); // pop rax
        }
        // Rearrange Linux syscall args `(rax=nr, rdi=a0, rsi=a1, rdx=a2, r10=a3, r8=a4, r9=a5)`
        // into System V C ABI `(rdi=nr, rsi=a0, rdx=a1, rcx=a2, r8=a3, r9=a4, [rsp]=a5)`:
        c.extend_from_slice(&[0x48, 0x83, 0xec, 0x08]); // sub rsp, 8 (pad for 16B alignment)
        c.extend_from_slice(&[0x41, 0x51]); // push r9 (arg6 = a5)
        c.extend_from_slice(&[0x4d, 0x89, 0xc1]); // mov r9, r8   (arg5 = a4)
        c.extend_from_slice(&[0x4d, 0x89, 0xd0]); // mov r8, r10  (arg4 = a3)
        c.extend_from_slice(&[0x48, 0x89, 0xd1]); // mov rcx, rdx (arg3 = a2)
        c.extend_from_slice(&[0x48, 0x89, 0xf2]); // mov rdx, rsi (arg2 = a1)
        c.extend_from_slice(&[0x48, 0x89, 0xfe]); // mov rsi, rdi (arg1 = a0)
        c.extend_from_slice(&[0x48, 0x89, 0xc7]); // mov rdi, rax (arg0 = nr)

        // Call `k4_syscall_dispatch` via `mov rax, imm64; call rax`!
        let fn_addr = k4_syscall_dispatch as *const () as usize as u64;
        c.extend_from_slice(&[0x48, 0xb8]);
        c.extend_from_slice(&fn_addr.to_le_bytes());
        c.extend_from_slice(&[0xff, 0xd0]); // call rax

        // Clean up stack arg + pad (16 bytes).
        c.extend_from_slice(&[0x48, 0x83, 0xc4, 0x10]); // add rsp, 16

        if pkru_guest_mask != 0 {
            // Re-lock warden pkey domain before returning to guest!
            c.push(0x50); // save return value rax
            c.push(0x50); // 16B pad
            c.push(0xb8); // mov eax, pkru_guest_mask
            c.extend_from_slice(&pkru_guest_mask.to_le_bytes());
            c.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
            c.extend_from_slice(&[0x31, 0xd2]); // xor edx, edx
            c.extend_from_slice(&[0x0f, 0x01, 0xef]); // wrpkru
            c.pop_or_emit_pop_rax();
        }

        // Restore all 16 guest XMM registers (`xmm0`..`xmm15`).
        for i in 0u8..16 {
            let disp = (i as u32 * 16).to_le_bytes();
            if i >= 8 {
                c.push(0x44); // REX.R
            }
            c.extend_from_slice(&[0x0f, 0x28, 0x84 | ((i & 7) << 3), 0x24]);
            c.extend_from_slice(&disp);
        }
        c.extend_from_slice(&[0x48, 0x81, 0xc4, 0x00, 0x01, 0x00, 0x00]); // add rsp, 256

        // Restore all guest GPRs preserved by `syscall` ABI + `r11` (slot_resume) + guest `rsp`!
        c.extend_from_slice(&[0x41, 0x59]); // pop r9
        c.extend_from_slice(&[0x41, 0x58]); // pop r8
        c.extend_from_slice(&[0x41, 0x5a]); // pop r10
        c.push(0x5a); // pop rdx
        c.push(0x5e); // pop rsi
        c.push(0x5f); // pop rdi
        c.extend_from_slice(&[0x41, 0x5b]); // pop r11
        c.push(0x5c); // pop rsp (restores guest rsp!)
        c.extend_from_slice(&[0x41, 0xff, 0xe3]); // jmp r11 (slot_resume!)
        c
    }

    trait VecPopHelper {
        fn pop_or_emit_pop_rax(&mut self);
    }
    impl VecPopHelper for Vec<u8> {
        fn pop_or_emit_pop_rax(&mut self) {
            self.extend_from_slice(&[0x48, 0x83, 0xc4, 0x08]); // add rsp, 8
            self.push(0x58); // pop rax
        }
    }

    struct K4RunResult {
        stdout: String,
        syscalls: u64,
        patched_sites: usize,
        used_hardware_wrpkru: bool,
    }

    fn run_k4_inprocess_guest(
        elf: &[u8],
        argv: &[&str],
        pku: &PkuProbe,
    ) -> Result<K4RunResult, String> {
        let host = LinuxHost::new();
        let mut guards: Vec<RawMmapGuard> = Vec::new();

        // Allocate a real hardware protection key if CPU+kernel support OSPKE.
        let mut warden_pkey: i32 = -1;
        let mut pkru_guest_mask: u32 = 0;
        if pku.hardware_usable {
            // SAFETY: Probed usable.
            let k = unsafe { syscall(SYS_PKEY_ALLOC, 0i64, 0i64) } as i32;
            if k > 0 && k < 16 {
                warden_pkey = k;
                // AD=1, WD=1 for key `k` -> bits `(2*k)` and `(2*k + 1)` set!
                pkru_guest_mask = 0b11u32 << (2 * k);
            }
        }
        struct PkeyGuard(i32);
        impl Drop for PkeyGuard {
            fn drop(&mut self) {
                if self.0 > 0 {
                    // SAFETY: Free allocated protection key.
                    unsafe {
                        let _ = syscall(SYS_PKEY_FREE, self.0 as c_long);
                    }
                }
            }
        }
        let _pkey_guard = PkeyGuard(warden_pkey);

        // Allocate `K4State` on its own page so `pkey_mprotect` can isolate it if hardware PKU works.
        // SAFETY: Anonymous RW page.
        let st_page = unsafe {
            mmap(
                core::ptr::null_mut(),
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if st_page == MAP_FAILED {
            return Err("mmap K4State page failed".into());
        }
        guards.push(RawMmapGuard {
            ptr: st_page,
            len: PAGE,
        });
        if warden_pkey > 0 {
            // SAFETY: Tag warden state page with hardware protection key `warden_pkey`.
            let _ = unsafe {
                syscall(
                    SYS_PKEY_MPROTECT,
                    st_page as c_long,
                    PAGE as c_long,
                    (PROT_READ | PROT_WRITE) as c_long,
                    warden_pkey as c_long,
                )
            };
        }

        // Map `K4_CODE_VA`, `K4_SLOTS_VA`, and `K4_STACK_VA`.
        let tramp = emit_k4_common_trampoline(pkru_guest_mask);
        // SAFETY: Fixed low-VA mappings disjoint from host PIE binary (`0x55xx..`).
        let p_code = unsafe {
            mmap(
                K4_CODE_VA as *mut c_void,
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p_code == MAP_FAILED {
            return Err("mmap K4_CODE_VA failed".into());
        }
        guards.push(RawMmapGuard {
            ptr: p_code,
            len: PAGE,
        });
        // SAFETY: Write trampoline and seal RX.
        unsafe {
            core::ptr::copy_nonoverlapping(tramp.as_ptr(), p_code.cast::<u8>(), tramp.len());
            if syscall(
                SYS_MPROTECT,
                K4_CODE_VA as c_long,
                PAGE as c_long,
                (PROT_READ | PROT_EXEC) as c_long,
            ) != 0
            {
                return Err("mprotect K4_CODE_VA RX failed".into());
            }
        }

        // SAFETY: Fixed slots page.
        let p_slots = unsafe {
            mmap(
                K4_SLOTS_VA as *mut c_void,
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p_slots == MAP_FAILED {
            return Err("mmap K4_SLOTS_VA failed".into());
        }
        guards.push(RawMmapGuard {
            ptr: p_slots,
            len: PAGE,
        });

        // SAFETY: Private warden trampoline stack.
        let p_wstack = unsafe {
            mmap(
                K4_STACK_VA as *mut c_void,
                K4_STACK_SIZE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p_wstack == MAP_FAILED {
            return Err("mmap K4_STACK_VA failed".into());
        }
        guards.push(RawMmapGuard {
            ptr: p_wstack,
            len: K4_STACK_SIZE,
        });

        // Map guest ELF `PT_LOAD` segments and statically patch all `syscall` sites in-place!
        let entry = read_u64_le(elf, 24);
        let phoff = read_u64_le(elf, 32) as usize;
        let phentsize = read_u16_le(elf, 54) as usize;
        let phnum = read_u16_le(elf, 56) as usize;

        let mut next_slot: u64 = 0;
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
            let va = p_vaddr & !0xfff;
            let page_off = (p_vaddr - va) as usize;
            let len = (page_off + p_memsz + PAGE - 1) & !(PAGE - 1);
            // SAFETY: Fixed low-VA guest ELF segment.
            let seg_ptr = unsafe {
                mmap(
                    va as *mut c_void,
                    len,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                )
            };
            if seg_ptr == MAP_FAILED {
                return Err(format!("mmap K4 guest segment 0x{va:x} failed"));
            }
            guards.push(RawMmapGuard { ptr: seg_ptr, len });
            // SAFETY: Copy ELF segment contents.
            unsafe {
                let dst = seg_ptr.cast::<u8>();
                if p_filesz > 0 {
                    core::ptr::copy_nonoverlapping(
                        elf.as_ptr().add(p_offset),
                        dst.add(page_off),
                        p_filesz,
                    );
                }
            }

            // Patch every `syscall` (`0f 05`) in executable text segments!
            if (p_flags & PF_X) != 0 {
                // SAFETY: Owned writable slice before sealing RX.
                let slice = unsafe { core::slice::from_raw_parts_mut(seg_ptr.cast::<u8>(), len) };
                let mut pos = 0usize;
                while pos + 2 <= len && next_slot < 64 {
                    if slice[pos] == 0x0f && slice[pos + 1] == 0x05 {
                        let syscall_va = va + pos as u64;
                        let rip = syscall_va + 2;
                        let page_rem = (PAGE_U64 - (rip & 0xfff)) as usize;
                        // Case A: forward-relocatable post-syscall instruction >= 3 bytes.
                        if let Some(post_len) = decode_relocatable_post_syscall(
                            &slice[pos + 2..pos + 2 + page_rem.min(15)],
                        ) {
                            let slot_va = K4_SLOTS_VA + next_slot * 64;
                            let resume_va = rip + post_len as u64;
                            if let (Some(slot_code), Some(patch_bytes)) = (
                                build_forward_micro_stub(
                                    slot_va,
                                    rip,
                                    K4_CODE_VA,
                                    &slice[pos + 2..pos + 2 + post_len],
                                    resume_va,
                                    None,
                                ),
                                build_jmp_rel32_patch(syscall_va, slot_va, 2 + post_len),
                            ) {
                                // SAFETY: Copy micro-stub into `K4_SLOTS_VA` and patch text.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        slot_code.as_ptr(),
                                        slot_va as *mut u8,
                                        slot_code.len(),
                                    );
                                }
                                slice[pos..pos + 2 + post_len].copy_from_slice(&patch_bytes);
                                next_slot += 1;
                                pos += 2 + post_len;
                                continue;
                            }
                        }
                        // Case B: `mov eax, imm32; syscall` (7 bytes ending at `pos + 2`, e.g. `exit_group`).
                        if pos >= 5 && slice[pos - 5] == 0xb8 {
                            let nr = u32::from_le_bytes(slice[pos - 4..pos].try_into().unwrap());
                            let site_start = va + (pos - 5) as u64;
                            let slot_va = K4_SLOTS_VA + next_slot * 64;
                            if let (Some(slot_code), Some(patch_bytes)) = (
                                build_forward_micro_stub(
                                    slot_va,
                                    rip,
                                    K4_CODE_VA,
                                    &[],
                                    rip,
                                    Some(nr),
                                ),
                                build_jmp_rel32_patch(site_start, slot_va, 7),
                            ) {
                                // SAFETY: Copy micro-stub and patch 7-byte `mov eax, imm32; syscall`.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        slot_code.as_ptr(),
                                        slot_va as *mut u8,
                                        slot_code.len(),
                                    );
                                }
                                slice[pos - 5..pos + 2].copy_from_slice(&patch_bytes);
                                next_slot += 1;
                                pos += 2;
                                continue;
                            }
                        }
                    }
                    pos += 1;
                }
            }

            let mut prot = PROT_NONE;
            if (p_flags & PF_R) != 0 {
                prot |= PROT_READ;
            }
            if (p_flags & PF_W) != 0 {
                prot |= PROT_WRITE;
            }
            if (p_flags & PF_X) != 0 {
                prot |= PROT_EXEC;
            }
            // SAFETY: Seal guest segment protections (W^X).
            unsafe {
                if syscall(SYS_MPROTECT, va as c_long, len as c_long, prot as c_long) != 0 {
                    return Err(format!("mprotect K4 segment 0x{va:x} failed"));
                }
            }
        }

        // Seal `K4_SLOTS_VA` RX.
        // SAFETY: Valid slots page.
        unsafe {
            if syscall(
                SYS_MPROTECT,
                K4_SLOTS_VA as c_long,
                PAGE as c_long,
                (PROT_READ | PROT_EXEC) as c_long,
            ) != 0
            {
                return Err("mprotect K4_SLOTS_VA RX failed".into());
            }
        }

        // Map guest stack.
        let stack_len = (K3_GUEST_STACK_PAGES * PAGE_U64) as usize;
        let stack_base = K3_GUEST_STACK_TOP - stack_len as u64;
        // SAFETY: Fixed low-VA guest stack.
        let stack_ptr = unsafe {
            mmap(
                stack_base as *mut c_void,
                stack_len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if stack_ptr == MAP_FAILED {
            return Err("mmap K4 guest stack failed".into());
        }
        guards.push(RawMmapGuard {
            ptr: stack_ptr,
            len: stack_len,
        });
        let initial_rsp = populate_stack(stack_ptr.cast::<u8>(), stack_len, stack_base, argv);

        let mut stdout: Vec<u8> = Vec::new();
        let st = st_page as *mut K4State;
        // SAFETY: Initialize `K4State` on owned page.
        unsafe {
            (*st).host_ptr = &host as *const LinuxHost;
            (*st).stdout_ptr = &mut stdout as *mut Vec<u8>;
            (*st).saved_host_rsp = 0;
            (*st).exit_code = 0;
            (*st).syscall_count = 0;
            (*st).warden_pkey = warden_pkey;
            (*st).pkru_guest_mask = pkru_guest_mask;
        }
        K4_ACTIVE_STATE.store(st as u64, Ordering::Release);

        // SAFETY: Jumps into patched `scoreboard_guest` and returns via `k4_leave_guest` on `exit_group`.
        unsafe {
            let saved_rsp_ptr = core::ptr::addr_of_mut!((*st).saved_host_rsp);
            k4_enter_guest(entry, initial_rsp, saved_rsp_ptr, pkru_guest_mask);
        }
        K4_ACTIVE_STATE.store(0, Ordering::Release);

        // SAFETY: Read final exit status & syscall count.
        let (exit_code, syscalls) = unsafe { ((*st).exit_code, (*st).syscall_count) };
        if exit_code != 0 {
            return Err(format!("K4 in-process guest exited with code {exit_code}"));
        }
        Ok(K4RunResult {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            syscalls,
            patched_sites: next_slot as usize,
            used_hardware_wrpkru: warden_pkey > 0,
        })
    }

    // -----------------------------------------------------------------------
    // Orchestrator & Report
    // -----------------------------------------------------------------------

    pub fn run() {
        let _ = K3_GUEST_MMAP_BASE;
        let tmp = TempDir::new("bench");
        let guest_bin = compile_guest(&tmp.0);
        let guest_elf = fs::read(&guest_bin).expect("read scoreboard_guest");
        let sy_arg = SYSCALL_ITERS.to_string();

        let pku = probe_hardware_pku();
        let runsc_info = detect_runsc();

        // 1. Native Linux
        let native_ns = run_cmd_bounded(Command::new(&guest_bin).args(["syscall", &sy_arg]))
            .and_then(|s| parse_kv_f64(&s, "syscall_ns"));

        // 2. gVisor `runsc --platform=systrap`
        let runsc_systrap_ns = if let Some((ref runsc_path, _)) = runsc_info {
            let root = TempDir::new("runsc-systrap");
            run_cmd_bounded(Command::new(runsc_path).args([
                &format!("--root={}", root.0.display()),
                "--platform=systrap",
                "--network=none",
                "--rootless",
                "do",
                guest_bin.to_str().unwrap(),
                "syscall",
                &sy_arg,
            ]))
            .and_then(|s| parse_kv_f64(&s, "syscall_ns"))
        } else {
            Err("runsc not installed".into())
        };

        // 3. rvisor `SeccompTrapPlatform` (unpatched `SECCOMP_RET_TRAP` baseline)
        let unpatched_ns = run_unpatched_systrap(&guest_elf, &["guest", "syscall", &sy_arg])
            .and_then(|s| parse_kv_f64(&s, "syscall_ns"));

        // 4. rvisor K3 + syscall-site patching (isolated seccomp stub, 0 SIGSYS on hot sites)
        let k3_patched = run_k3_patched_guest(&guest_elf, &["guest", "syscall", &sy_arg]);
        let k3_wall = run_k3_patched_guest(&guest_elf, &["guest", "syscall", "100000"]);
        let k3_patched_ns = k3_patched
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|r| parse_kv_f64(&r.stdout, "syscall_ns"));

        // 5. rvisor K4 (in-process patched trampoline; real WRPKRU if OSPKE=1, else lower bound)
        let k4_res = run_k4_inprocess_guest(&guest_elf, &["guest", "syscall", &sy_arg], &pku);
        let k4_wall_t0 = Instant::now();
        let k4_wall_res = run_k4_inprocess_guest(&guest_elf, &["guest", "syscall", "500000"], &pku);
        let k4_wall_ms = k4_wall_t0.elapsed().as_secs_f64() * 1e3;
        let k4_ns = k4_res
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|r| parse_kv_f64(&r.stdout, "syscall_ns"));

        let fmt_ns = |r: &Result<f64, String>| match r {
            Ok(v) => format!("{v:.1} ns ({:.3} us)", v / 1000.0),
            Err(e) => format!("n/a ({e})"),
        };

        println!("=== Without-KVM Syscall Comparison: K3 Patching vs K4 (MPK/PKU) vs runsc ===");
        println!(
            "guest: freestanding scoreboard_guest.c ({} B) | workload: SYS_getpid ({} iters, 500 warmup)",
            guest_elf.len(),
            SYSCALL_ITERS
        );
        if let Some((_, ref ver)) = runsc_info {
            println!("runsc: {ver}");
        }
        println!(
            "PKU/MPK hardware probe: CPUID(7,0).ECX PKU={} OSPKE={} | SYS_pkey_alloc(0,0)={} (errno={}) | usable={}",
            u8::from(pku.cpuid_pku),
            u8::from(pku.cpuid_ospke),
            pku.pkey_alloc_rc,
            pku.pkey_alloc_errno,
            pku.hardware_usable
        );
        println!();
        println!("| Runtime / Mechanism | `getpid` latency | Trust Boundary | Notes |");
        println!("|---|---:|---|---|");
        println!(
            "| native Linux | {} | host kernel | host kernel directly |",
            fmt_ns(&native_ns)
        );
        println!(
            "| runsc --platform=systrap | {} | separate stub process | {} |",
            fmt_ns(&runsc_systrap_ns),
            runsc_info
                .as_ref()
                .map(|(_, v)| v.as_str())
                .unwrap_or("missing")
        );
        println!(
            "| rvisor K3 unpatched (`SeccompTrapPlatform`) | {} | separate stub process | SECCOMP_RET_TRAP (SIGSYS + rt_sigreturn + shm spin) |",
            fmt_ns(&unpatched_ns)
        );
        let k3_wall_str = k3_wall
            .as_ref()
            .ok()
            .and_then(|r| {
                parse_kv_f64(&r.stdout, "total_ns").ok().map(|g| {
                    format!(
                        "100k-wall={:.2}ms/guest={:.2}ms",
                        r.host_wall_ns as f64 / 1e6,
                        g / 1e6
                    )
                })
            })
            .unwrap_or_else(|| "wall-err".into());
        let k3_note = match &k3_patched {
            Ok(r) => format!(
                "prototype (not like-for-like, unbounded spin); patched_sites={}, sigsys_traps={}, patched_calls={}, MAP_PRIVATE CoW verified={}, {}",
                r.patched_sites,
                r.sigsys_traps,
                r.patched_syscalls,
                r.backing_cow_verified,
                k3_wall_str
            ),
            Err(e) => format!("error: {e}"),
        };
        println!(
            "| rvisor K3 + syscall-site patching (`usertrap`) | {} | forked prototype stub (not production isolation) | {} |",
            fmt_ns(&k3_patched_ns),
            k3_note
        );
        let k4_wall_str = k4_wall_res
            .as_ref()
            .ok()
            .and_then(|r| {
                parse_kv_f64(&r.stdout, "total_ns")
                    .ok()
                    .map(|g| format!("500k-wall={k4_wall_ms:.2}ms/guest={:.2}ms", g / 1e6))
            })
            .unwrap_or_else(|| "wall-err".into());
        if pku.hardware_usable {
            let k4_note = match &k4_res {
                Ok(r) => format!(
                    "in-process patched trampoline WITH hardware WRPKRU; patched_sites={}, calls={}, {}",
                    r.patched_sites, r.syscalls, k4_wall_str
                ),
                Err(e) => format!("error: {e}"),
            };
            println!(
                "| rvisor K4 (in-process + hardware WRPKRU) | {} | **SINGLE process (guest+warden shared)** | {} |",
                fmt_ns(&k4_ns),
                k4_note
            );
        } else {
            println!(
                "| rvisor K4 (in-process + hardware WRPKRU) | *(empty — unavailable)* | **SINGLE process (guest+warden shared)** | CPUID PKU={} OSPKE={}, SYS_pkey_alloc=-1 (errno={} ENOSPC); hypervisor masks PKU |",
                u8::from(pku.cpuid_pku),
                u8::from(pku.cpuid_ospke),
                pku.pkey_alloc_errno
            );
            let k4_note = match &k4_res {
                Ok(r) => format!(
                    "lower bound WITHOUT WRPKRU (hardware PKU unavailable); patched_sites={}, calls={}, used_wrpkru={}, {}",
                    r.patched_sites, r.syscalls, r.used_hardware_wrpkru, k4_wall_str
                ),
                Err(e) => format!("error: {e}"),
            };
            println!(
                "| rvisor K4 lower bound (in-process, NO WRPKRU) | {} | **SINGLE process (NO memory isolation)** | {} |",
                fmt_ns(&k4_ns),
                k4_note
            );
        }
        println!();
        println!("K4 Security Trade-Off (B:F7.1, B:F7.3):");
        println!(
            "  - WRPKRU (0f 01 ef) is an unprivileged Ring-3 instruction; any guest JIT, native extension,"
        );
        println!(
            "    or ROP gadget can execute WRPKRU(0) and gain full R/W access to warden memory."
        );
        println!(
            "  - Guest and warden share one OS process/address space: one compromised thread compromises"
        );
        println!(
            "    the whole sandbox kernel, and M8 live upgrades must replace warden code inside every guest."
        );
        println!("  - Not suitable for multi-tenant hosts without an outer VM boundary.");
    }
}
