#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Reproducible 3-column (`native | runsc | rvisor`) live guest cold-start,
//! snapshot, and lazy-restore benchmark suite for `rvisor-warden`.
//!
//! Run optimised with one command:
//! ```sh
//! cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Measures, on the exact same machine and in the same run (3 trials, reporting
//! median and min..max spread):
//! 1. **Cold start-up + 4 MiB working-set init (`native | runsc | rvisor`):**
//!    runs the exact same pure-Rust static x86-64 ELF64 binary directly on native
//!    Linux, under gVisor `runsc --platform=systrap --rootless do`, and inside
//!    `rvisor-warden` (`PtracePlatform`, `KvmPlatform`, and `rvisor-warden --run`
//!    CLI subprocess).
//! 2. **Live 16 MiB guest Full & Delta snapshots (`PtracePlatform` & `KvmPlatform`):**
//!    measures STW pause, background commit time, total wall time, dirty pages
//!    committed, clean pages reused, and data/index bytes written (`Full` 16 MiB
//!    vs `Delta` 64 KiB = 16 dirty pages).
//! 3. **Live 16 MiB guest lazy restore via `PagerClientBlobStore` (`rvisor-ring`):**
//!    measures cold lazy restore vs warm `BlobProfile`-preloaded restore (with
//!    zero artificial guest sleep wait because the captured `nanosleep` deadline
//!    has elapsed before the restore timer starts) and `RestoreMode::Clone`.
//! 4. **Real unprivileged `runsc` 16 MiB checkpoint & restore (`--platform=systrap`):**
//!    runs the **exact same 16 MiB x86-64 guest ELF64 binary** inside an
//!    unprivileged Linux user+mount namespace (`unshare -Urm`) with standard OCI
//!    `runsc --ignore-cgroups --network=none create/start/checkpoint/restore`,
//!    measuring `checkpoint --image-path`, `restore --background=true --detach`
//!    (background/lazy), `restore --background=false --detach` (eager), and
//!    foreground `restore` exit-0 verification. Gracefully leaves cells empty with
//!    the exact reason if `runsc` or `unshare -Urm` is unavailable on the host.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId, PlacementEpoch};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden::snapshot::connect_pager_blob_store;
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions, SnapshotMode};
use rvisor_worker_pager::{PagerBlobStore, PagerConfig, PagerDaemon, SandboxRegistration};

const PAGE_SIZE: usize = 4096;
const TRIALS: usize = 3;

const COLDSTART_PAGES: u64 = 1024; // 4 MiB working set
const SNAPSHOT_PAGES: u64 = 4096; // 16 MiB live working set
const DELTA_DIRTY_PAGES: u64 = 16; // 64 KiB mutated (0.39% of 16 MiB)
const P0_SLEEP_MS: u64 = 180; // Phase-0 sleep window for rvisor Full snapshot
const P1_WAIT_MS: u64 = 2000; // Phase-1 CLOCK_REALTIME window for rvisor Delta & runsc checkpoint (headroom for heavy host load)
const P1_POLL_STEP_NS: u64 = 250_000; // 250 us nanosleep step inside CLOCK_REALTIME wait loop

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const COLDSTART_TIMEOUT: Duration = Duration::from_secs(30);
const RUNSC_CMD_TIMEOUT: Duration = Duration::from_secs(30);
const RUNSC_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_REPLY_GRACE: Duration = Duration::from_secs(5);

const SALT_V0: u64 = 0xA55A_0000_0000_0000;
const SALT_V1: u64 = 0x5AA5_1111_0000_0000;
const CANARY_RBX: u64 = 0x1122_3344_5566_7788;
const CANARY_R14: u64 = 0xCAFE_BABE_DEAD_BEEF;
const CANARY_R15: u64 = 0x0123_4567_89AB_CDEF;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ConsoleCapture {
    buf: Mutex<Vec<u8>>,
    cv: Condvar,
}

impl ConsoleCapture {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            buf: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        })
    }

    fn push(&self, bytes: &[u8]) {
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        g.extend_from_slice(bytes);
        self.cv.notify_all();
    }

    fn clear(&self) {
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }

    fn text(&self) -> String {
        let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&g).into_owned()
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if String::from_utf8_lossy(&g).contains(needle) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
    }
}

struct ConsoleBenchGuard {
    capture: Arc<ConsoleCapture>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleBenchGuard {
    fn install() -> Self {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let lock = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let capture = ConsoleCapture::new();
        let sink_cap = Arc::clone(&capture);
        set_console_sink(Some(Arc::new(move |bytes| sink_cap.push(bytes))));
        Self {
            capture,
            _lock: lock,
        }
    }
}

impl Drop for ConsoleBenchGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

// ============================================================================
// Pure-Rust x86-64 Static ELF64 Builder
// ============================================================================

struct X86Asm {
    code: Vec<u8>,
    rodata: Vec<u8>,
    rodata_patches: Vec<(usize, usize)>,
    branch_patches: Vec<(usize, usize)>,
    labels: Vec<Option<usize>>,
}

impl X86Asm {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            rodata: Vec::new(),
            rodata_patches: Vec::new(),
            branch_patches: Vec::new(),
            labels: Vec::new(),
        }
    }

    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    fn bind_label(&mut self, id: usize) {
        self.labels[id] = Some(self.code.len());
    }

    fn add_rodata(&mut self, bytes: &[u8]) -> usize {
        while !self.rodata.len().is_multiple_of(16) {
            self.rodata.push(0);
        }
        let off = self.rodata.len();
        self.rodata.extend_from_slice(bytes);
        off
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn mov_r64_imm64(&mut self, reg: u8, imm: u64) {
        let rex = if reg >= 8 { 0x49 } else { 0x48 };
        self.emit(&[rex, 0xB8 + (reg & 7)]);
        self.emit(&imm.to_le_bytes());
    }

    fn syscall(&mut self) {
        self.emit(&[0x0F, 0x05]);
    }

    fn lea_rsi_rodata(&mut self, rodata_off: usize) {
        self.emit(&[0x48, 0x8D, 0x35]);
        let patch_at = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.rodata_patches.push((patch_at, rodata_off));
    }

    fn jcc_rel32(&mut self, opcode2: u8, label: usize) {
        self.emit(&[0x0F, opcode2]);
        let patch_at = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.branch_patches.push((patch_at, label));
    }

    fn jmp_rel32(&mut self, label: usize) {
        self.emit(&[0xE9]);
        let patch_at = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.branch_patches.push((patch_at, label));
    }

    fn emit_write_stdout(&mut self, msg: &[u8]) {
        let off = self.add_rodata(msg);
        self.mov_r64_imm64(0, 1); // SYS_write
        self.mov_r64_imm64(7, 1); // fd 1
        self.lea_rsi_rodata(off);
        self.mov_r64_imm64(2, msg.len() as u64);
        self.syscall();
    }

    fn emit_nanosleep_ms(&mut self, ms: u64) {
        let tv_sec = ms / 1000;
        let tv_nsec = (ms % 1000) * 1_000_000;
        self.mov_r64_imm64(0, tv_nsec);
        self.emit(&[0x50]);
        self.mov_r64_imm64(0, tv_sec);
        self.emit(&[0x50]);
        self.emit(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
        self.emit(&[0x31, 0xF6]); // xor esi, esi
        self.mov_r64_imm64(0, 35); // SYS_nanosleep
        self.syscall();
        self.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
    }

    /// Read `CLOCK_REALTIME` into `[rsp..rsp+16]` and return total nanoseconds in `rax`.
    /// Clobbers `rax`, `rcx`, `rdx`, `rsi`, `rdi`, `r11`; preserves `rbx`, `r12..r15`.
    fn emit_read_realtime_ns_to_rax(&mut self) {
        self.mov_r64_imm64(0, 228); // SYS_clock_gettime
        self.mov_r64_imm64(7, 0); // CLOCK_REALTIME
        self.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
        self.syscall();
        self.emit(&[0x48, 0x8B, 0x04, 0x24]); // mov rax, [rsp] (tv_sec)
        self.mov_r64_imm64(2, 1_000_000_000); // rdx = 1e9
        self.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx
        self.emit(&[0x48, 0x03, 0x44, 0x24, 0x08]); // add rax, [rsp + 8] (tv_nsec)
    }

    /// Set `r13 = CLOCK_REALTIME + wait_ms` (ns). Preserves `rbx`, `r12`, `r14`, `r15`.
    fn emit_realtime_deadline_ms(&mut self, wait_ms: u64) {
        self.emit(&[0x48, 0x83, 0xEC, 0x10]); // sub rsp, 16
        self.emit_read_realtime_ns_to_rax();
        self.mov_r64_imm64(2, wait_ms * 1_000_000);
        self.emit(&[0x48, 0x01, 0xD0]); // add rax, rdx
        self.emit(&[0x49, 0x89, 0xC5]); // mov r13, rax (deadline_ns)
        self.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
    }

    /// Wait until `CLOCK_REALTIME >= r13`, sleeping in short `step_ns` `nanosleep`
    /// increments so BOTH `rvisor` and gVisor `runsc` (which pauses
    /// `CLOCK_MONOTONIC` across checkpoint/restore while advancing `CLOCK_REALTIME`)
    /// resume immediately after restore once the wall-clock deadline has elapsed.
    /// Preserves `rbx`, `r12`, `r13`, `r14`, `r15`.
    fn emit_realtime_wait_until_r13(&mut self, step_ns: u64) {
        self.emit(&[0x48, 0x83, 0xEC, 0x20]); // sub rsp, 32 ([rsp..16]=ts, [rsp+16..32]=sleep req)
        self.mov_r64_imm64(0, 0);
        self.emit(&[0x48, 0x89, 0x44, 0x24, 0x10]); // mov [rsp + 16], 0 (tv_sec)
        self.mov_r64_imm64(0, step_ns);
        self.emit(&[0x48, 0x89, 0x44, 0x24, 0x18]); // mov [rsp + 24], step_ns (tv_nsec)

        let loop_lbl = self.new_label();
        let done_lbl = self.new_label();
        self.bind_label(loop_lbl);
        self.emit_read_realtime_ns_to_rax();
        self.emit(&[0x4C, 0x39, 0xE8]); // cmp rax, r13
        self.jcc_rel32(0x83, done_lbl); // jae done
        self.emit(&[0x48, 0x8D, 0x7C, 0x24, 0x10]); // lea rdi, [rsp + 16]
        self.emit(&[0x31, 0xF6]); // xor esi, esi
        self.mov_r64_imm64(0, 35); // SYS_nanosleep
        self.syscall();
        self.jmp_rel32(loop_lbl);
        self.bind_label(done_lbl);
        self.emit(&[0x48, 0x83, 0xC4, 0x20]); // add rsp, 32
    }

    fn emit_exit_group(&mut self, code: u64) {
        self.mov_r64_imm64(0, 231);
        self.mov_r64_imm64(7, code);
        self.syscall();
        self.emit(&[0x0F, 0x0B]);
    }

    fn emit_mmap_anon_to_r12(&mut self, num_pages: u64, fail_lbl: usize) {
        self.mov_r64_imm64(0, 9); // SYS_mmap
        self.mov_r64_imm64(7, 0);
        self.mov_r64_imm64(6, num_pages * (PAGE_SIZE as u64));
        self.mov_r64_imm64(2, 3); // PROT_READ | PROT_WRITE
        self.mov_r64_imm64(10, 0x22); // MAP_PRIVATE | MAP_ANONYMOUS
        self.mov_r64_imm64(8, u64::MAX);
        self.mov_r64_imm64(9, 0);
        self.syscall();
        self.emit(&[0x48, 0x85, 0xC0]);
        self.jcc_rel32(0x88, fail_lbl);
        self.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax
    }

    /// Touch every page (stride 4096 bytes, writing first and last qword per page)
    /// so every 4 KiB page is faulted, non-zero, and cryptographically fingerprinted.
    fn emit_touch_pages_stride(&mut self, start_page: u64, end_page: u64, salt: u64) {
        let start_byte = start_page * (PAGE_SIZE as u64);
        let end_byte = end_page * (PAGE_SIZE as u64);
        self.mov_r64_imm64(1, start_byte); // rcx
        self.mov_r64_imm64(2, end_byte); // rdx
        self.mov_r64_imm64(6, salt); // rsi
        let loop_lbl = self.new_label();
        let done_lbl = self.new_label();
        self.bind_label(loop_lbl);
        self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
        self.jcc_rel32(0x83, done_lbl);
        self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
        self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
        self.emit(&[0x49, 0x89, 0x04, 0x0C]); // mov [r12 + rcx], rax
        self.emit(&[0x48, 0x81, 0xC1]); // add rcx, 4096
        self.emit(&(PAGE_SIZE as u32).to_le_bytes());
        self.jmp_rel32(loop_lbl);
        self.bind_label(done_lbl);
    }

    /// Verify every page `[start_page .. end_page)` in 4 KiB stride (faulting every page!).
    fn emit_verify_pages_stride(
        &mut self,
        start_page: u64,
        end_page: u64,
        salt: u64,
        fail_lbl: usize,
    ) {
        let start_byte = start_page * (PAGE_SIZE as u64);
        let end_byte = end_page * (PAGE_SIZE as u64);
        self.mov_r64_imm64(1, start_byte);
        self.mov_r64_imm64(2, end_byte);
        self.mov_r64_imm64(6, salt);
        let loop_lbl = self.new_label();
        let done_lbl = self.new_label();
        self.bind_label(loop_lbl);
        self.emit(&[0x48, 0x39, 0xD1]);
        self.jcc_rel32(0x83, done_lbl);
        self.emit(&[0x48, 0x89, 0xF0]);
        self.emit(&[0x48, 0x31, 0xC8]);
        self.emit(&[0x49, 0x39, 0x04, 0x0C]); // cmp [r12 + rcx], rax
        self.jcc_rel32(0x85, fail_lbl);
        self.emit(&[0x48, 0x81, 0xC1]);
        self.emit(&(PAGE_SIZE as u32).to_le_bytes());
        self.jmp_rel32(loop_lbl);
        self.bind_label(done_lbl);
    }

    fn build_elf64(mut self) -> Vec<u8> {
        const BASE_VADDR: u64 = 0x0040_0000;
        const CODE_OFFSET: usize = 0x1000;

        let mut rodata_start = self.code.len();
        while !rodata_start.is_multiple_of(16) {
            self.code.push(0x90);
            rodata_start += 1;
        }
        for &(patch_at, rodata_off) in &self.rodata_patches {
            let disp = i32::try_from((rodata_start + rodata_off) as i64 - (patch_at + 4) as i64)
                .expect("disp32");
            self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
        }
        for &(patch_at, label_id) in &self.branch_patches {
            let target = self.labels[label_id].expect("bound") as i64;
            let disp = i32::try_from(target - (patch_at + 4) as i64).expect("disp32");
            self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
        }

        let total_size = CODE_OFFSET + self.code.len() + self.rodata.len();
        let mut elf = vec![0u8; total_size];
        let mut e_ident = [0u8; 16];
        e_ident[0..4].copy_from_slice(&ELF_MAGIC);
        e_ident[4] = ELFCLASS64;
        e_ident[5] = ELFDATA2LSB;
        e_ident[6] = EV_CURRENT;

        let ehdr = Elf64Ehdr {
            e_ident,
            e_type: ET_EXEC,
            e_machine: EM_X86_64,
            e_version: 1,
            e_entry: BASE_VADDR + (CODE_OFFSET as u64),
            e_phoff: ELF64_EHDR_SIZE as u64,
            e_shoff: 0,
            e_flags: 0,
            e_ehsize: ELF64_EHDR_SIZE as u16,
            e_phentsize: ELF64_PHDR_SIZE as u16,
            e_phnum: 1,
            e_shentsize: 0,
            e_shnum: 0,
            e_shstrndx: 0,
        };
        let phdr = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R | PF_X,
            p_offset: 0,
            p_vaddr: BASE_VADDR,
            p_paddr: BASE_VADDR,
            p_filesz: total_size as u64,
            p_memsz: total_size as u64,
            p_align: PAGE_SIZE as u64,
        };
        elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
        elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
        elf[CODE_OFFSET..CODE_OFFSET + self.code.len()].copy_from_slice(&self.code);
        elf[CODE_OFFSET + self.code.len()..total_size].copy_from_slice(&self.rodata);
        elf
    }
}

/// Cold-start guest: `mmap`s `num_pages` (4 MiB), touches & verifies every page, prints `OK\n`, exits `0`.
fn build_coldstart_elf(num_pages: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail = a.new_label();
    a.emit_mmap_anon_to_r12(num_pages, fail);
    a.emit_touch_pages_stride(0, num_pages, SALT_V0);
    a.emit_verify_pages_stride(0, num_pages, SALT_V0, fail);
    a.emit_write_stdout(b"OK\n");
    a.emit_exit_group(0);
    a.bind_label(fail);
    a.emit_exit_group(99);
    a.build_elf64()
}

/// Snapshot/delta/restore benchmark guest (16 MiB working set) shared identically
/// between `rvisor-warden` (`Ptrace` / `KVM`) and gVisor `runsc` (`systrap`):
/// 1. `mmap` 4,096 pages (16 MiB), touch all 4,096 pages with `SALT_V0`, load GPR canaries,
///    print `P0\n`, `nanosleep(p0_sleep_ms)` (rvisor Full snapshot window).
/// 2. Mutate `dirty_pages` (16 pages = 64 KiB) to `SALT_V1`, print `P1\n`, wait `p1_wait_ms`
///    against `CLOCK_REALTIME` in 250 us steps (rvisor Delta & `runsc checkpoint` window).
/// 3. Once wall-clock deadline has elapsed, print `RESUMED\n`, verify GPR canaries,
///    verify `0..dirty_pages == SALT_V1`, verify `dirty_pages..total == SALT_V0`
///    (faulting all 4,096 pages = 16 MiB), print `VERIFIED\n`, exit `0`.
fn build_snapshot_bench_elf(
    total_pages: u64,
    dirty_pages: u64,
    p0_sleep_ms: u64,
    p1_wait_ms: u64,
) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail_mmap = a.new_label();
    let fail_v1 = a.new_label();
    let fail_v0 = a.new_label();
    let fail_gpr = a.new_label();

    a.emit_mmap_anon_to_r12(total_pages, fail_mmap);
    a.emit_touch_pages_stride(0, total_pages, SALT_V0);
    a.mov_r64_imm64(3, CANARY_RBX);
    a.mov_r64_imm64(14, CANARY_R14);
    a.mov_r64_imm64(15, CANARY_R15);
    a.emit_write_stdout(b"P0\n");
    a.emit_nanosleep_ms(p0_sleep_ms);

    a.emit_touch_pages_stride(0, dirty_pages, SALT_V1);
    a.emit_realtime_deadline_ms(p1_wait_ms);
    a.emit_write_stdout(b"P1\n");
    a.emit_realtime_wait_until_r13(P1_POLL_STEP_NS);

    // Emit immediate post-sleep resume marker so restore benchmarks measure BOTH
    // time-to-first-resumed-syscall (ready) AND full 16 MiB page-fault + verify wall time!
    a.emit_write_stdout(b"RESUMED\n");
    a.mov_r64_imm64(0, CANARY_RBX);
    a.emit(&[0x48, 0x39, 0xC3]);
    a.jcc_rel32(0x85, fail_gpr);
    a.mov_r64_imm64(0, CANARY_R14);
    a.emit(&[0x49, 0x39, 0xC6]);
    a.jcc_rel32(0x85, fail_gpr);
    a.mov_r64_imm64(0, CANARY_R15);
    a.emit(&[0x49, 0x39, 0xC7]);
    a.jcc_rel32(0x85, fail_gpr);

    a.emit_verify_pages_stride(0, dirty_pages, SALT_V1, fail_v1);
    a.emit_verify_pages_stride(dirty_pages, total_pages, SALT_V0, fail_v0);
    a.emit_write_stdout(b"VERIFIED\n");
    a.emit_exit_group(0);

    a.bind_label(fail_mmap);
    a.emit_exit_group(10);
    a.bind_label(fail_v1);
    a.emit_exit_group(21);
    a.bind_label(fail_v0);
    a.emit_exit_group(22);
    a.bind_label(fail_gpr);
    a.emit_exit_group(30);

    a.build_elf64()
}

fn boot_from_elf(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
    ResolvedColdBoot {
        rootfs: None,
        elf_bytes,
        argv: vec![b"/bench-guest".to_vec()],
        envp: Vec::new(),
        execfn: b"/bench-guest".to_vec(),
        tty: false,
    }
}

fn stats_f64(samples: &[f64]) -> (f64, f64, f64) {
    let mut s = samples.to_vec();
    s.sort_by(f64::total_cmp);
    let mid = s.len() / 2;
    let med = if s.len() % 2 == 1 {
        s[mid]
    } else {
        0.5 * (s[mid - 1] + s[mid])
    };
    (med, s[0], s[s.len() - 1])
}

fn fmt_ms(samples: &[f64]) -> String {
    let (med, min, max) = stats_f64(samples);
    format!("{med:.2} ms ({min:.2}..{max:.2})")
}

struct CmdOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    elapsed: Duration,
}

/// Reap `child` within `timeout`, otherwise kill and reap it and return `None`.
fn wait_or_kill(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_micros(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Run `cmd` with stdout/stderr redirected to files (never pipes, so a daemonized
/// grandchild cannot hold them open), killing it if it outlives `timeout`.
fn run_timeout(cmd: &mut Command, timeout: Duration) -> Result<CmdOutput, String> {
    let dir = TempDirGuard::new("rvisor-bench-cmd");
    let out_path = dir.path().join("out");
    let err_path = dir.path().join("err");
    let out = fs::File::create(&out_path).map_err(|e| format!("create stdout file: {e}"))?;
    let err = fs::File::create(&err_path).map_err(|e| format!("create stderr file: {e}"))?;
    let t0 = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("spawn {cmd:?}: {e}"))?;
    let status = wait_or_kill(&mut child, timeout)
        .ok_or_else(|| format!("{cmd:?} timed out after {timeout:?}"))?;
    let elapsed = t0.elapsed();
    Ok(CmdOutput {
        status,
        stdout: fs::read(&out_path).unwrap_or_default(),
        stderr: fs::read(&err_path).unwrap_or_default(),
        elapsed,
    })
}

fn find_runsc() -> Option<(PathBuf, String)> {
    let candidates = ["/usr/local/bin/runsc", "/usr/bin/runsc", "runsc"];
    for cand in candidates {
        let out = run_timeout(Command::new(cand).arg("--version"), PROBE_TIMEOUT);
        if let Ok(out) = out
            && out.status.success()
        {
            let ver = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("unknown")
                .trim()
                .to_owned();
            return Some((PathBuf::from(cand), ver));
        }
    }
    None
}

fn kvm_available() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

fn run_command_expect_ok(cmd: &mut Command, label: &str) -> Duration {
    let out = run_timeout(cmd, COLDSTART_TIMEOUT)
        .unwrap_or_else(|e| panic!("failed to run {label}: {e}"));
    assert!(
        out.status.success(),
        "{label} failed ({:?}): stdout={:?} stderr={:?}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("OK\n"),
        "{label} missing OK marker: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    out.elapsed
}

/// `RVISOR_BENCH_KEEP_ZERO_PAGES=1` turns off `CaptureOptions::discard_zero_pages`, for
/// before/after runs of the same binary.
fn capture_options(job: JobId, mode: SnapshotMode) -> CaptureOptions {
    let mut opts = CaptureOptions::durable_delta(job, HostArch::X86_64);
    opts.mode = mode;
    opts.discard_zero_pages = std::env::var_os("RVISOR_BENCH_KEEP_ZERO_PAGES").is_none();
    opts
}

/// Host memory committed (`st_blocks`) across this process's memfds, one count per inode.
fn memfd_committed_kib() -> u64 {
    let mut inodes = std::collections::HashMap::new();
    for entry in fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let is_memfd =
            fs::read_link(&path).is_ok_and(|t| t.to_string_lossy().starts_with("/memfd:"));
        if let Some(m) = is_memfd.then(|| fs::metadata(&path).ok()).flatten() {
            inodes.insert((m.dev(), m.ino()), m.blocks() / 2);
        }
    }
    inodes.values().sum()
}

/// Resident set size (KiB) of this process from `/proc/self/statm` (1 procfs read).
fn process_rss_kib() -> u64 {
    let Ok(s) = fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let Some(rss_pages) = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return 0;
    };
    rss_pages * (PAGE_SIZE as u64 / 1024)
}

#[derive(Default)]
struct BackendBenchMetrics {
    full_stw_ms: Vec<f64>,
    full_bg_ms: Vec<f64>,
    full_total_ms: Vec<f64>,
    full_data_bytes: u64,
    full_index_bytes: u64,
    full_scanned: u64,
    /// Committed memfd KiB before the Full snapshot, after it, and after the Delta.
    memfd_kib: [u64; 3],

    delta_stw_ms: Vec<f64>,
    delta_bg_ms: Vec<f64>,
    delta_total_ms: Vec<f64>,
    delta_data_bytes: u64,
    delta_index_bytes: u64,
    delta_dirty_pages: u64,
    delta_clean_reused: u64,
    delta_scanned: u64,

    cold_restore_ready_ms: Vec<f64>,
    cold_restore_total_ms: Vec<f64>,
    cold_pages_faulted: u64,
    cold_blob_reads: u64,
    cold_pager_resolves: u64,
    cold_local_span_hits: u64,

    warm_restore_preload_ms: Vec<f64>,
    warm_restore_ready_ms: Vec<f64>,
    warm_restore_total_ms: Vec<f64>,
    warm_page_in_calls: u64,
    warm_pages_faulted: u64,
    warm_cache_hits: u64,
    warm_blob_reads: u64,
    warm_rss_delta_kib: Vec<f64>,

    warm_bulk_preload_ms: Vec<f64>,
    warm_bulk_ready_ms: Vec<f64>,
    warm_bulk_total_ms: Vec<f64>,
    warm_bulk_pages_mapped: u64,
    warm_bulk_page_in_calls: u64,
    warm_bulk_pages_faulted: u64,
    warm_bulk_cache_hits: u64,
    warm_bulk_blob_reads: u64,
    warm_bulk_rss_delta_kib: Vec<f64>,

    clone_ready_ms: Vec<f64>,
    clone_total_ms: Vec<f64>,
}

fn bench_rvisor_backend(
    backend: PlatformBackend,
    label: &str,
    snap_elf: &[u8],
    console: &ConsoleBenchGuard,
) -> BackendBenchMetrics {
    let mut m = BackendBenchMetrics::default();

    for trial in 0..TRIALS {
        let dir = TempDirGuard::new(&format!("rvisor-snap-bench-{label}-{trial}"));
        let blob_dir = dir.path().join("blobs");
        let cache_dir = dir.path().join("pager-cache");
        let sock_path = dir.path().join("pager.sock");
        let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let store: Arc<dyn BlobStore> = Arc::clone(&backing) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut orig = RunningSandbox::launch_on_backend(backend, boot_from_elf(snap_elf.to_vec()))
            .unwrap_or_else(|e| panic!("launch {label} trial {trial}: {e}"));
        assert!(
            console.capture.wait_for("P0\n", Duration::from_secs(10)),
            "{label} trial {trial} missing P0"
        );

        // 1. Live STW Full snapshot (16 MiB)
        let job1 = JobId::new(10, (trial as u64) * 10 + 1);
        let memfd_before = memfd_committed_kib();
        let t_full = Instant::now();
        let full = orig
            .snapshot_live(&store, capture_options(job1, SnapshotMode::Full))
            .expect("live Full snapshot");
        let full_wall = t_full.elapsed().as_secs_f64() * 1000.0;
        let memfd_after_full = memfd_committed_kib();
        m.full_scanned = full.stats.dirty_pages_scanned;
        m.full_stw_ms.push(full.stats.stw_pause_ns as f64 / 1e6);
        m.full_bg_ms
            .push(full.stats.background_commit_ns as f64 / 1e6);
        m.full_total_ms.push(full_wall);
        m.full_data_bytes = full.stats.memory_data_bytes_written;
        m.full_index_bytes = full.stats.index_bytes_written;

        // 2. Live STW Delta snapshot (64 KiB = 16 pages dirty out of 16 MiB)
        assert!(
            console.capture.wait_for("P1\n", Duration::from_secs(10)),
            "{label} trial {trial} missing P1"
        );
        let p1_seen = Instant::now();
        let t_delta = Instant::now();
        let delta = orig
            .snapshot_live(&store, capture_options(job1, SnapshotMode::Delta))
            .expect("live Delta snapshot");
        let delta_wall = t_delta.elapsed().as_secs_f64() * 1000.0;
        m.memfd_kib = [memfd_before, memfd_after_full, memfd_committed_kib()];
        m.delta_scanned = delta.stats.dirty_pages_scanned;
        m.delta_stw_ms.push(delta.stats.stw_pause_ns as f64 / 1e6);
        m.delta_bg_ms
            .push(delta.stats.background_commit_ns as f64 / 1e6);
        m.delta_total_ms.push(delta_wall);
        m.delta_data_bytes = delta.stats.memory_data_bytes_written;
        m.delta_index_bytes = delta.stats.index_bytes_written;
        m.delta_dirty_pages = delta.stats.dirty_pages_committed;
        m.delta_clean_reused = delta.stats.clean_pages_reused;

        // Terminate original completely before starting pager + restore benchmarks.
        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("orig exit");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);
        drop(orig);

        // Start real worker PagerDaemon backed by the LocalDirStore.
        let daemon = PagerDaemon::new(
            PagerConfig::new(&cache_dir),
            Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
        )
        .expect("start PagerDaemon");
        daemon.bind_unix(&sock_path).expect("bind pager socket");

        // Ensure the P1 CLOCK_REALTIME wait deadline has already elapsed BEFORE timing restore
        // so restore wall time measures pure lazy restore + page fault + 16 MiB verify (0ms sleep)!
        let wait_until = p1_seen + Duration::from_millis(P1_WAIT_MS + 50);
        let now = Instant::now();
        if now < wait_until {
            thread::sleep(wait_until - now);
        }

        // 3. Cold lazy restore via PagerClientBlobStore (`rvisor-ring`), recording BlobProfile.
        let job2 = JobId::new(10, (trial as u64) * 10 + 2);
        daemon
            .register_sandbox(SandboxRegistration::new(job2, 1, PlacementEpoch(1)))
            .expect("register job2");
        let pager_2 = connect_pager_blob_store(job2, &sock_path).expect("connect pager 2");
        let pager_2_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_2) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut cold_opts = RestoreOptions::resume(1);
        cold_opts.record_profile_key = Some("bench-16mib".into());
        let t_cold = Instant::now();
        let (mut cold_sb, _) = RunningSandbox::restore_on_backend(
            backend,
            &pager_2_dyn,
            &delta.manifest_id,
            cold_opts,
        )
        .expect("cold lazy restore");
        assert!(
            console
                .capture
                .wait_for("RESUMED\n", Duration::from_secs(10)),
            "{label} cold restore missing RESUMED"
        );
        let cold_ready_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        let cold_comp = cold_sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("cold restore exit");
        let cold_total_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(cold_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(cold_comp.live_frames_after_teardown, 0);
        assert!(console.capture.text().contains("VERIFIED\n"));

        let bstats = cold_sb.backing_stats();
        let pstats = pager_2.stats();
        m.cold_restore_ready_ms.push(cold_ready_ms);
        m.cold_restore_total_ms.push(cold_total_ms);
        m.cold_pages_faulted = bstats.pages_faulted;
        m.cold_blob_reads = bstats.blob_reads;
        m.cold_pager_resolves = pstats.pager_resolves;
        m.cold_local_span_hits = pstats.local_span_hits;
        let profile = cold_sb.finish_blob_profile().expect("BlobProfile");
        drop(cold_sb);

        // 4a. Warm BlobProfile-preloaded restore (demand-faulting: bulk_map_preloaded=false).
        let job3 = JobId::new(10, (trial as u64) * 10 + 3);
        daemon
            .register_sandbox(SandboxRegistration::new(job3, 1, PlacementEpoch(1)))
            .expect("register job3");
        let pager_3 = connect_pager_blob_store(job3, &sock_path).expect("connect pager 3");
        let pager_3_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_3) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut warm_opts = RestoreOptions::resume(1);
        warm_opts.preload_profile = Some(profile.clone());
        warm_opts.bulk_map_preloaded = false;
        let rss_before_warm = process_rss_kib();
        let t_warm = Instant::now();
        let (mut warm_sb, warm_info) = RunningSandbox::restore_on_backend(
            backend,
            &pager_3_dyn,
            &delta.manifest_id,
            warm_opts,
        )
        .expect("warm demand-fault restore");
        let warm_preload_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let rss_after_warm_restore = process_rss_kib();
        assert!(
            console
                .capture
                .wait_for("RESUMED\n", Duration::from_secs(10)),
            "{label} warm demand-fault restore missing RESUMED"
        );
        let warm_ready_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_comp = warm_sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("warm demand-fault restore exit");
        let warm_total_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(warm_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(warm_comp.live_frames_after_teardown, 0);
        assert!(console.capture.text().contains("VERIFIED\n"));
        assert!(warm_info.preload_report.pages_preloaded >= SNAPSHOT_PAGES);
        assert_eq!(warm_info.preload_report.pages_bulk_mapped, 0);

        let wstats = warm_sb.backing_stats();
        m.warm_restore_preload_ms.push(warm_preload_ms);
        m.warm_restore_ready_ms.push(warm_ready_ms);
        m.warm_restore_total_ms.push(warm_total_ms);
        m.warm_page_in_calls = wstats.page_in_calls;
        m.warm_pages_faulted = wstats.pages_faulted;
        m.warm_cache_hits = wstats.warm_cache_hits;
        m.warm_blob_reads = wstats.blob_reads;
        m.warm_rss_delta_kib
            .push(rss_after_warm_restore.saturating_sub(rss_before_warm) as f64);
        drop(warm_sb);

        // 4b. Warm BlobProfile-preloaded restore (bulk-mapping: bulk_map_preloaded=true).
        let job3b = JobId::new(10, (trial as u64) * 10 + 5);
        daemon
            .register_sandbox(SandboxRegistration::new(job3b, 1, PlacementEpoch(1)))
            .expect("register job3b");
        let pager_3b = connect_pager_blob_store(job3b, &sock_path).expect("connect pager 3b");
        let pager_3b_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_3b) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut bulk_opts = RestoreOptions::resume(1);
        bulk_opts.preload_profile = Some(profile);
        bulk_opts.bulk_map_preloaded = true;
        let rss_before_bulk = process_rss_kib();
        let t_bulk = Instant::now();
        let (mut bulk_sb, bulk_info) = RunningSandbox::restore_on_backend(
            backend,
            &pager_3b_dyn,
            &delta.manifest_id,
            bulk_opts,
        )
        .expect("warm bulk-map restore");
        let bulk_preload_ms = t_bulk.elapsed().as_secs_f64() * 1000.0;
        let rss_after_bulk_restore = process_rss_kib();
        assert!(
            console
                .capture
                .wait_for("RESUMED\n", Duration::from_secs(10)),
            "{label} warm bulk-map restore missing RESUMED"
        );
        let bulk_ready_ms = t_bulk.elapsed().as_secs_f64() * 1000.0;
        let bulk_comp = bulk_sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("warm bulk-map restore exit");
        let bulk_total_ms = t_bulk.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(bulk_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(bulk_comp.live_frames_after_teardown, 0);
        assert!(console.capture.text().contains("VERIFIED\n"));
        assert!(bulk_info.preload_report.pages_bulk_mapped >= SNAPSHOT_PAGES);

        let b_bulk_stats = bulk_sb.backing_stats();
        m.warm_bulk_preload_ms.push(bulk_preload_ms);
        m.warm_bulk_ready_ms.push(bulk_ready_ms);
        m.warm_bulk_total_ms.push(bulk_total_ms);
        m.warm_bulk_pages_mapped = bulk_info.preload_report.pages_bulk_mapped;
        m.warm_bulk_page_in_calls = b_bulk_stats.page_in_calls;
        m.warm_bulk_pages_faulted = b_bulk_stats.pages_faulted;
        m.warm_bulk_cache_hits = b_bulk_stats.warm_cache_hits;
        m.warm_bulk_blob_reads = b_bulk_stats.blob_reads;
        m.warm_bulk_rss_delta_kib
            .push(rss_after_bulk_restore.saturating_sub(rss_before_bulk) as f64);
        drop(bulk_sb);
        drop(pager_3b_dyn);
        drop(pager_3b);

        // 5. Live RestoreMode::Clone via PagerClientBlobStore.
        let job4 = JobId::new(10, (trial as u64) * 10 + 4);
        daemon
            .register_sandbox(SandboxRegistration::new(job4, 1, PlacementEpoch(1)))
            .expect("register job4");
        let pager_4 = connect_pager_blob_store(job4, &sock_path).expect("connect pager 4");
        let pager_4_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_4) as Arc<dyn BlobStore>;

        console.capture.clear();
        let t_clone = Instant::now();
        let (mut clone_sb, _) = RunningSandbox::restore_on_backend(
            backend,
            &pager_4_dyn,
            &delta.manifest_id,
            RestoreOptions::clone_sandbox(1, job4, Some("10.0.1.4/32".into())),
        )
        .expect("live clone restore");
        assert!(
            console
                .capture
                .wait_for("RESUMED\n", Duration::from_secs(10)),
            "{label} clone missing RESUMED"
        );
        let clone_ready_ms = t_clone.elapsed().as_secs_f64() * 1000.0;
        let clone_comp = clone_sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("clone exit");
        let clone_total_ms = t_clone.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(clone_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(clone_comp.live_frames_after_teardown, 0);
        m.clone_ready_ms.push(clone_ready_ms);
        m.clone_total_ms.push(clone_total_ms);

        drop(clone_sb);
        drop(pager_4_dyn);
        drop(pager_4);
        drop(pager_3_dyn);
        drop(pager_3);
        drop(pager_2_dyn);
        drop(pager_2);
        daemon.shutdown();
    }

    m
}

// ============================================================================
// Unprivileged `runsc` 16 MiB Checkpoint & Restore Driver (`unshare -Urm`)
// ============================================================================

const UNSHARE_SH_DRIVER: &str = r#"
while IFS= read -r count; do
    [ "$count" = "EXIT" ] && break
    IFS= read -r t_sec || break
    IFS= read -r out_file || break
    IFS= read -r err_file || break
    set --
    i=0
    while [ "$i" -lt "$count" ]; do
        IFS= read -r arg || break 2
        set -- "$@" "$arg"
        i=$((i + 1))
    done
    timeout -k 2 "$t_sec" "$@" </dev/null >"$out_file" 2>"$err_file"
    printf 'RC:%d\n' "$?"
done
"#;

const OCI_CONFIG_JSON: &str = r#"{
    "ociVersion": "1.0.0",
    "process": {
        "terminal": false,
        "user": {
            "uid": 0,
            "gid": 0
        },
        "args": [
            "/bench-guest"
        ],
        "env": [
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        ],
        "cwd": "/"
    },
    "root": {
        "path": "rootfs",
        "readonly": false
    },
    "hostname": "runsc",
    "mounts": [
        {
            "destination": "/proc",
            "type": "proc",
            "source": "proc"
        },
        {
            "destination": "/dev",
            "type": "tmpfs",
            "source": "tmpfs"
        }
    ],
    "linux": {
        "namespaces": [
            {
                "type": "pid"
            },
            {
                "type": "ipc"
            },
            {
                "type": "uts"
            },
            {
                "type": "mount"
            }
        ]
    }
}
"#;

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn write_oci_bundle(bundle_dir: &Path, guest_elf: &[u8]) -> Result<(), String> {
    let rootfs = bundle_dir.join("rootfs");
    fs::create_dir_all(&rootfs).map_err(|e| format!("create rootfs: {e}"))?;
    let guest_path = rootfs.join("bench-guest");
    fs::write(&guest_path, guest_elf).map_err(|e| format!("write guest ELF: {e}"))?;
    let mut perms = fs::metadata(&guest_path)
        .map_err(|e| format!("stat guest ELF: {e}"))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&guest_path, perms).map_err(|e| format!("chmod guest ELF: {e}"))?;
    fs::write(bundle_dir.join("config.json"), OCI_CONFIG_JSON)
        .map_err(|e| format!("write config.json: {e}"))?;
    Ok(())
}

fn probe_unshare_urm() -> Result<(), String> {
    let out = run_timeout(
        Command::new("unshare").args(["-Urm", "--", "/bin/sh", "-c", "printf OK"]),
        PROBE_TIMEOUT,
    )
    .map_err(|e| format!("unshare -Urm unavailable: {e}"))?;
    if !out.status.success() || out.stdout != b"OK" {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!(
            "unshare -Urm unavailable (status={:?}, stderr={stderr})",
            out.status.code()
        ));
    }
    Ok(())
}

/// Persistent unprivileged `unshare -Urm` OCI command session.
///
/// Every `runsc` invocation runs inside the same user+mount namespace under
/// `timeout(1)`, with stdin from `/dev/null` and stdout/stderr redirected to
/// regular files so background sentry/gofer processes never hold protocol pipes
/// open. Replies are read on a separate thread and awaited with a deadline. Any
/// failure poisons the session; `Drop` then kills and reaps the shell and runs a
/// fresh, bounded `unshare -Urm -- runsc delete -force` for every tracked container.
struct UnshareRunscSession {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<String>,
    runsc_bin: PathBuf,
    root_dir: PathBuf,
    tmp_dir: PathBuf,
    active_cids: Vec<String>,
    cmd_seq: u64,
    poisoned: bool,
}

impl UnshareRunscSession {
    fn spawn(runsc_bin: &Path, root_dir: &Path, tmp_dir: &Path) -> Result<Self, String> {
        let session_err = fs::File::create(tmp_dir.join("unshare-session.err"))
            .map_err(|e| format!("create session stderr file: {e}"))?;
        let mut child = Command::new("unshare")
            .args(["-Urm", "--", "/bin/sh", "-c", UNSHARE_SH_DRIVER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(session_err))
            .spawn()
            .map_err(|e| format!("spawn unshare -Urm session: {e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            replies,
            runsc_bin: runsc_bin.to_path_buf(),
            root_dir: root_dir.to_path_buf(),
            tmp_dir: tmp_dir.to_path_buf(),
            active_cids: Vec::new(),
            cmd_seq: 0,
            poisoned: false,
        })
    }

    fn track_container(&mut self, cid: &str) {
        if !self.active_cids.iter().any(|c| c == cid) {
            self.active_cids.push(cid.to_owned());
        }
    }

    fn runsc_argv(&self, sub_args: &[&str]) -> Vec<String> {
        let mut argv = vec![
            self.runsc_bin.to_string_lossy().into_owned(),
            format!("--root={}", self.root_dir.display()),
            "--platform=systrap".to_owned(),
            "--ignore-cgroups".to_owned(),
            "--network=none".to_owned(),
        ];
        argv.extend(sub_args.iter().map(|a| (*a).to_owned()));
        argv
    }

    fn runsc_to_files(
        &mut self,
        sub_args: &[&str],
        out_file: &Path,
        err_file: &Path,
        timeout: Duration,
    ) -> Result<i32, String> {
        if self.poisoned {
            return Err("unshare -Urm session poisoned by an earlier failure".to_owned());
        }
        let result = self.exchange(sub_args, out_file, err_file, timeout);
        self.poisoned |= result.is_err();
        result
    }

    fn exchange(
        &mut self,
        sub_args: &[&str],
        out_file: &Path,
        err_file: &Path,
        timeout: Duration,
    ) -> Result<i32, String> {
        let argv = self.runsc_argv(sub_args);
        let timeout = timeout.max(Duration::from_millis(100));
        let mut msg = format!(
            "{}\n{:.3}\n{}\n{}\n",
            argv.len(),
            timeout.as_secs_f64(),
            out_file.display(),
            err_file.display()
        );
        for arg in &argv {
            msg.push_str(arg);
            msg.push('\n');
        }
        self.stdin
            .write_all(msg.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("write session command: {e}"))?;

        let reply_timeout = timeout + SESSION_REPLY_GRACE;
        let line = match self.replies.recv_timeout(reply_timeout) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "unshare -Urm session gave no reply to {sub_args:?} within {reply_timeout:?}"
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let err_txt = fs::read_to_string(self.tmp_dir.join("unshare-session.err"))
                    .unwrap_or_default();
                return Err(format!(
                    "unshare -Urm session closed unexpectedly: {}",
                    err_txt.trim()
                ));
            }
        };
        let code_str = line
            .trim()
            .strip_prefix("RC:")
            .ok_or_else(|| format!("unexpected session reply: {line:?}"))?;
        code_str
            .parse::<i32>()
            .map_err(|e| format!("parse exit code {code_str:?}: {e}"))
    }

    fn runsc_capture(
        &mut self,
        sub_args: &[&str],
        timeout: Duration,
    ) -> Result<(i32, String, String), String> {
        let seq = self.cmd_seq;
        self.cmd_seq += 1;
        let out_file = self.tmp_dir.join(format!("cmd-{seq}.out"));
        let err_file = self.tmp_dir.join(format!("cmd-{seq}.err"));
        let rc = self.runsc_to_files(sub_args, &out_file, &err_file, timeout)?;
        let out_txt = fs::read_to_string(&out_file).unwrap_or_default();
        let err_txt = fs::read_to_string(&err_file).unwrap_or_default();
        Ok((rc, out_txt, err_txt))
    }

    /// Untracks `cid` only once `delete -force` succeeded; otherwise `Drop` retries it.
    fn delete_container(&mut self, cid: &str) {
        if matches!(
            self.runsc_capture(&["delete", "-force", cid], RUNSC_CLEANUP_TIMEOUT),
            Ok((0, _, _))
        ) {
            self.active_cids.retain(|c| c != cid);
        }
    }
}

impl Drop for UnshareRunscSession {
    fn drop(&mut self) {
        for cid in self.active_cids.clone() {
            self.delete_container(&cid);
        }
        let grace = if self.poisoned {
            Duration::ZERO
        } else {
            let _ = self.stdin.write_all(b"EXIT\n");
            Duration::from_secs(2)
        };
        let _ = wait_or_kill(&mut self.child, grace);
        for cid in std::mem::take(&mut self.active_cids) {
            let mut cmd = Command::new("unshare");
            cmd.args(["-Urm", "--"])
                .args(self.runsc_argv(&["delete", "-force", &cid]));
            let _ = run_timeout(&mut cmd, RUNSC_CLEANUP_TIMEOUT);
        }
    }
}

#[derive(Default)]
struct RunscCheckpointMetrics {
    checkpoint_ms: Vec<f64>,
    ckpt_img_bytes: u64,
    pages_img_bytes: u64,
    pages_meta_bytes: u64,
    ckpt_total_bytes: u64,

    restore_bg_cmd_ms: Vec<f64>,
    restore_bg_resumed_ms: Vec<f64>,
    restore_bg_verified_ms: Vec<f64>,

    restore_eager_cmd_ms: Vec<f64>,
    restore_eager_resumed_ms: Vec<f64>,
    restore_eager_verified_ms: Vec<f64>,

    restore_fg_exit0_ms: Vec<f64>,
}

fn wait_for_file_marker(path: &Path, needle: &[u8], timeout: Duration) -> Option<Instant> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(bytes) = fs::read(path)
            && bytes_contains(&bytes, needle)
        {
            return Some(Instant::now());
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_micros(200));
    }
}

/// Joins the watcher thread on scope exit, signalling `stop` first so a panic
/// does not leave it polling until its own deadline.
struct WatcherGuard<T> {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<T>>,
}

impl<T: Send + 'static> WatcherGuard<T> {
    fn new(stop: Arc<AtomicBool>, f: impl FnOnce() -> T + Send + 'static) -> Self {
        Self {
            stop,
            handle: Some(thread::spawn(f)),
        }
    }

    fn join(mut self) -> T {
        let handle = self.handle.take().expect("watcher handle");
        handle.join().expect("join stdout watcher")
    }
}

impl<T> Drop for WatcherGuard<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn measure_runsc_detach_restore(
    session: &mut UnshareRunscSession,
    bundle_dir: &Path,
    ckpt_dir: &Path,
    out_dir: &Path,
    cid: &str,
    background: bool,
) -> (f64, f64, f64) {
    let out_file = out_dir.join(format!("restore-{cid}.out"));
    let err_file = out_dir.join(format!("restore-{cid}.err"));
    fs::write(&out_file, b"").expect("create restore stdout file");
    fs::write(&err_file, b"").expect("create restore stderr file");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let watch_path = out_file.clone();
    let t0 = Instant::now();
    let watcher = WatcherGuard::new(stop, move || -> (Option<f64>, Option<f64>) {
        let mut resumed_ms: Option<f64> = None;
        let mut verified_ms: Option<f64> = None;
        let deadline = t0 + Duration::from_secs(10);
        while !stop_w.load(Ordering::Relaxed) && Instant::now() < deadline {
            if let Ok(data) = fs::read(&watch_path) {
                if resumed_ms.is_none() && bytes_contains(&data, b"RESUMED\n") {
                    resumed_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
                if verified_ms.is_none() && bytes_contains(&data, b"VERIFIED\n") {
                    verified_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                    break;
                }
            }
            thread::sleep(Duration::from_micros(100));
        }
        (resumed_ms, verified_ms)
    });

    session.track_container(cid);
    let bundle_str = bundle_dir.to_string_lossy().into_owned();
    let image_flag = format!("--image-path={}", ckpt_dir.display());
    let bg_flag = format!("--background={background}");
    let rc = session
        .runsc_to_files(
            &[
                "restore",
                "--bundle",
                &bundle_str,
                &image_flag,
                &bg_flag,
                "--detach",
                cid,
            ],
            &out_file,
            &err_file,
            RUNSC_CMD_TIMEOUT,
        )
        .expect("runsc restore --detach session error");
    let cmd_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let err_txt = fs::read_to_string(&err_file).unwrap_or_default();
    assert_eq!(
        rc, 0,
        "runsc restore --background={background} --detach {cid} failed (rc={rc}): {err_txt:?}"
    );

    let (resumed_ms, verified_ms) = watcher.join();
    let out_bytes = fs::read(&out_file).unwrap_or_default();
    let resumed_ms = resumed_ms.unwrap_or_else(|| {
        panic!(
            "runsc restore (bg={background}) {cid} missing RESUMED marker; out={:?} err={err_txt:?}",
            String::from_utf8_lossy(&out_bytes)
        )
    });
    let verified_ms = verified_ms.unwrap_or_else(|| {
        panic!(
            "runsc restore (bg={background}) {cid} missing VERIFIED marker; out={:?} err={err_txt:?}",
            String::from_utf8_lossy(&out_bytes)
        )
    });

    // Confirm the restored container has exited cleanly: if still running, wait for
    // exitStatus 0; otherwise verify state reports "stopped".
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st_rc, st_out, _) = session
            .runsc_capture(&["state", cid], RUNSC_CLEANUP_TIMEOUT)
            .expect("runsc state after restore");
        if st_rc == 0 && st_out.contains("\"stopped\"") {
            break;
        }
        let (w_rc, w_out, _) = session
            .runsc_capture(
                &["wait", cid],
                stop_deadline.saturating_duration_since(Instant::now()),
            )
            .expect("runsc wait after restore");
        if w_rc == 0 {
            assert!(
                w_out.contains("\"exitStatus\":0") || w_out.contains("\"exitStatus\": 0"),
                "runsc wait {cid} non-zero exitStatus: {w_out:?}"
            );
            break;
        }
        assert!(
            Instant::now() < stop_deadline,
            "runsc container {cid} did not reach stopped state; state={st_out:?}"
        );
        thread::sleep(Duration::from_millis(2));
    }

    session.delete_container(cid);
    (cmd_ms, resumed_ms, verified_ms)
}

fn bench_runsc_checkpoint_restore(
    runsc_bin: &Path,
    snap_elf: &[u8],
) -> Result<RunscCheckpointMetrics, String> {
    probe_unshare_urm()?;
    let mut m = RunscCheckpointMetrics::default();

    for trial in 0..TRIALS {
        let dir = TempDirGuard::new(&format!("rvisor-runsc-ckpt-{trial}"));
        let bundle_dir = dir.path().join("bundle");
        let root_dir = dir.path().join("root");
        let ckpt_dir = dir.path().join("ckpt");
        fs::create_dir_all(&root_dir).map_err(|e| format!("mkdir root: {e}"))?;
        fs::create_dir_all(&ckpt_dir).map_err(|e| format!("mkdir ckpt: {e}"))?;
        write_oci_bundle(&bundle_dir, snap_elf)?;

        let mut session = UnshareRunscSession::spawn(runsc_bin, &root_dir, dir.path())?;
        let cid_orig = format!("rvisor-orig-{trial}");
        let orig_out = dir.path().join("orig.out");
        let orig_err = dir.path().join("orig.err");
        fs::write(&orig_out, b"").map_err(|e| format!("create orig.out: {e}"))?;
        fs::write(&orig_err, b"").map_err(|e| format!("create orig.err: {e}"))?;

        session.track_container(&cid_orig);
        let bundle_str = bundle_dir.to_string_lossy().into_owned();
        let rc = session.runsc_to_files(
            &["create", "--bundle", &bundle_str, &cid_orig],
            &orig_out,
            &orig_err,
            RUNSC_CMD_TIMEOUT,
        )?;
        if rc != 0 {
            let err_txt = fs::read_to_string(&orig_err).unwrap_or_default();
            if trial == 0 {
                return Err(format!(
                    "runsc create in unshare -Urm failed (rc={rc}): {}",
                    err_txt.trim()
                ));
            }
            panic!("runsc create trial {trial} failed (rc={rc}): {err_txt:?}");
        }

        let (start_rc, _, start_err) =
            session.runsc_capture(&["start", &cid_orig], RUNSC_CMD_TIMEOUT)?;
        if start_rc != 0 {
            if trial == 0 {
                return Err(format!(
                    "runsc start in unshare -Urm failed (rc={start_rc}): {}",
                    start_err.trim()
                ));
            }
            panic!("runsc start trial {trial} failed (rc={start_rc}): {start_err:?}");
        }

        // Wait until guest completes 16 MiB init (P0) + 64 KiB delta mutation and emits P1\n.
        let p1_seen = wait_for_file_marker(&orig_out, b"P1\n", Duration::from_secs(10))
            .unwrap_or_else(|| {
                let txt =
                    String::from_utf8_lossy(&fs::read(&orig_out).unwrap_or_default()).into_owned();
                panic!("runsc trial {trial} missing P1 marker; stdout={txt:?}");
            });

        // Verify container is actively running before checkpointing.
        let (st_rc, st_out, st_err) =
            session.runsc_capture(&["state", &cid_orig], RUNSC_CMD_TIMEOUT)?;
        assert_eq!(st_rc, 0, "runsc state failed: {st_err:?}");
        assert!(
            st_out.contains("\"running\""),
            "expected runsc container {cid_orig} status running before checkpoint, got {st_out:?}"
        );

        // 1. Measure 16 MiB `runsc checkpoint --image-path=<ckpt_dir>`
        let image_flag = format!("--image-path={}", ckpt_dir.display());
        let t_ckpt = Instant::now();
        let (ck_rc, _, ck_err) =
            session.runsc_capture(&["checkpoint", &image_flag, &cid_orig], RUNSC_CMD_TIMEOUT)?;
        let ckpt_ms = t_ckpt.elapsed().as_secs_f64() * 1000.0;
        if ck_rc != 0 {
            if trial == 0 {
                return Err(format!(
                    "runsc checkpoint in unshare -Urm failed (rc={ck_rc}): {}",
                    ck_err.trim()
                ));
            }
            panic!("runsc checkpoint trial {trial} failed (rc={ck_rc}): {ck_err:?}");
        }
        m.checkpoint_ms.push(ckpt_ms);

        let ckpt_img = fs::metadata(ckpt_dir.join("checkpoint.img"))
            .map(|md| md.len())
            .unwrap_or(0);
        let pages_img = fs::metadata(ckpt_dir.join("pages.img"))
            .map(|md| md.len())
            .unwrap_or(0);
        let pages_meta = fs::metadata(ckpt_dir.join("pages_meta.img"))
            .map(|md| md.len())
            .unwrap_or(0);
        let mut total_bytes = 0u64;
        for entry in fs::read_dir(&ckpt_dir).map_err(|e| format!("read ckpt dir: {e}"))? {
            let entry = entry.map_err(|e| format!("read ckpt entry: {e}"))?;
            if let Ok(md) = entry.metadata()
                && md.is_file()
            {
                total_bytes += md.len();
            }
        }
        assert!(
            pages_img >= SNAPSHOT_PAGES * (PAGE_SIZE as u64),
            "expected runsc pages.img >= 16 MiB, got {pages_img} B"
        );
        m.ckpt_img_bytes = ckpt_img;
        m.pages_img_bytes = pages_img;
        m.pages_meta_bytes = pages_meta;
        m.ckpt_total_bytes = total_bytes;

        session.delete_container(&cid_orig);

        // Wait until the P1 CLOCK_REALTIME deadline has elapsed before timing restore
        // (matching bench_rvisor_backend so neither runtime pays artificial sleep wait!).
        let wait_until = p1_seen + Duration::from_millis(P1_WAIT_MS + 50);
        let now = Instant::now();
        if now < wait_until {
            thread::sleep(wait_until - now);
        }

        // 2. Measure `runsc restore --background=true --detach` (default lazy/background restore)
        let cid_bg = format!("rvisor-bg-{trial}");
        let (bg_cmd, bg_resumed, bg_verified) = measure_runsc_detach_restore(
            &mut session,
            &bundle_dir,
            &ckpt_dir,
            dir.path(),
            &cid_bg,
            true,
        );
        m.restore_bg_cmd_ms.push(bg_cmd);
        m.restore_bg_resumed_ms.push(bg_resumed);
        m.restore_bg_verified_ms.push(bg_verified);

        // 3. Measure `runsc restore --background=false --detach` (eager restore)
        let cid_eager = format!("rvisor-eager-{trial}");
        let (eager_cmd, eager_resumed, eager_verified) = measure_runsc_detach_restore(
            &mut session,
            &bundle_dir,
            &ckpt_dir,
            dir.path(),
            &cid_eager,
            false,
        );
        m.restore_eager_cmd_ms.push(eager_cmd);
        m.restore_eager_resumed_ms.push(eager_resumed);
        m.restore_eager_verified_ms.push(eager_verified);

        // 4. Foreground `runsc restore --background=true` (no `--detach`) to directly
        //    assert restored guest exit status == 0 and measure full CLI exit-0 time.
        let cid_fg = format!("rvisor-fg-{trial}");
        let fg_out = dir.path().join("fg.out");
        let fg_err = dir.path().join("fg.err");
        fs::write(&fg_out, b"").map_err(|e| format!("create fg.out: {e}"))?;
        fs::write(&fg_err, b"").map_err(|e| format!("create fg.err: {e}"))?;
        session.track_container(&cid_fg);
        let t_fg = Instant::now();
        let fg_rc = session.runsc_to_files(
            &[
                "restore",
                "--bundle",
                &bundle_str,
                &image_flag,
                "--background=true",
                &cid_fg,
            ],
            &fg_out,
            &fg_err,
            RUNSC_CMD_TIMEOUT,
        )?;
        let fg_ms = t_fg.elapsed().as_secs_f64() * 1000.0;
        let fg_out_bytes = fs::read(&fg_out).unwrap_or_default();
        let fg_err_txt = fs::read_to_string(&fg_err).unwrap_or_default();
        assert_eq!(
            fg_rc, 0,
            "foreground runsc restore {cid_fg} exited non-zero ({fg_rc}): err={fg_err_txt:?}"
        );
        assert!(
            bytes_contains(&fg_out_bytes, b"VERIFIED\n"),
            "foreground runsc restore {cid_fg} missing VERIFIED marker: {:?}",
            String::from_utf8_lossy(&fg_out_bytes)
        );
        m.restore_fg_exit0_ms.push(fg_ms);
        session.delete_container(&cid_fg);

        drop(session);
        drop(dir);
    }

    Ok(m)
}

const FAKE_RUNSC_SH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$(dirname "$0")/calls.log"
case "$*" in *hang*) exec sleep 60 ;; esac
"#;

#[test]
fn runsc_session_bounds_wedged_command_and_dead_shell_cleanup() {
    if let Err(reason) = probe_unshare_urm() {
        eprintln!("skipping: {reason}");
        return;
    }
    let dir = TempDirGuard::new("rvisor-runsc-session-drop");
    let fake = dir.path().join("fake-runsc");
    fs::write(&fake, FAKE_RUNSC_SH).expect("write fake runsc");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod fake runsc");
    let root = dir.path().join("root");
    fs::create_dir_all(&root).expect("mkdir root");

    let mut session = UnshareRunscSession::spawn(&fake, &root, dir.path()).expect("spawn session");
    let t0 = Instant::now();
    let (rc, _, _) = session
        .runsc_capture(&["hang"], Duration::from_secs(1))
        .expect("reply after shell-side timeout");
    assert_eq!(rc, 124, "timeout(1) exit code");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());

    session.track_container("cid-orphan");
    session.child.kill().expect("kill session shell");
    session.child.wait().expect("reap session shell");
    assert!(
        session
            .runsc_capture(&["state", "cid-orphan"], Duration::from_secs(1))
            .is_err()
    );
    assert!(session.poisoned);

    let t1 = Instant::now();
    drop(session);
    assert!(t1.elapsed() < Duration::from_secs(10), "{:?}", t1.elapsed());
    let calls = fs::read_to_string(dir.path().join("calls.log")).expect("read calls.log");
    assert!(
        calls
            .lines()
            .any(|l| l.ends_with("delete -force cid-orphan")),
        "fresh fallback delete missing: {calls:?}"
    );
}

#[test]
#[ignore = "bench: run optimised with --release -- --ignored --nocapture --test-threads=1"]
fn bench_three_column_startup_and_live_snapshot_restore() {
    let console = ConsoleBenchGuard::install();
    let dir = TempDirGuard::new("rvisor-3col-snap-bench");
    let cold_elf = build_coldstart_elf(COLDSTART_PAGES);
    let cold_bin = dir.path().join("coldstart-guest");
    fs::write(&cold_bin, &cold_elf).expect("write coldstart ELF");
    let mut perms = fs::metadata(&cold_bin).expect("stat").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&cold_bin, perms).expect("chmod +x");

    let runsc = find_runsc();
    let has_kvm = kvm_available();

    // ---- Part A: 3-column cold start-up + 4 MiB working-set init ----
    let mut native_ms = Vec::with_capacity(TRIALS);
    let mut runsc_ms = Vec::with_capacity(TRIALS);
    let mut rvisor_ptrace_inproc_ms = Vec::with_capacity(TRIALS);
    let mut rvisor_kvm_inproc_ms = Vec::with_capacity(TRIALS);
    let mut rvisor_cli_ms = Vec::with_capacity(TRIALS);

    let warden_bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"));

    for trial in 0..TRIALS {
        // 1. Native Linux
        let mut cmd = Command::new(&cold_bin);
        native_ms.push(run_command_expect_ok(&mut cmd, "native coldstart").as_secs_f64() * 1000.0);

        // 2. gVisor runsc (--platform=systrap --rootless do)
        if let Some((ref runsc_bin, _)) = runsc {
            let runsc_root = dir.path().join(format!("runsc-root-{trial}"));
            fs::create_dir_all(&runsc_root).expect("mkdir runsc root");
            let mut cmd = Command::new(runsc_bin);
            cmd.arg(format!("--root={}", runsc_root.display()))
                .arg("--platform=systrap")
                .arg("--rootless")
                .arg("--ignore-cgroups")
                .arg("--network=none")
                .arg("do")
                .arg("-quiet")
                .arg(&cold_bin);
            runsc_ms
                .push(run_command_expect_ok(&mut cmd, "runsc coldstart").as_secs_f64() * 1000.0);
        }

        // 3. rvisor-warden --run (CLI subprocess, PtracePlatform)
        let mut cmd = Command::new(&warden_bin);
        cmd.env("RVISOR_PLATFORM", "ptrace")
            .arg("--run")
            .arg(&cold_bin);
        rvisor_cli_ms
            .push(run_command_expect_ok(&mut cmd, "rvisor-warden --run").as_secs_f64() * 1000.0);

        // 4. rvisor in-process RunningSandbox (PtracePlatform)
        console.capture.clear();
        let t0 = Instant::now();
        let mut sb = RunningSandbox::launch_on_backend(
            PlatformBackend::Ptrace,
            boot_from_elf(cold_elf.clone()),
        )
        .expect("launch ptrace");
        let comp = sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("ptrace exit");
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(comp.live_frames_after_teardown, 0);
        assert!(console.capture.text().contains("OK\n"));
        rvisor_ptrace_inproc_ms.push(elapsed);

        // 5. rvisor in-process RunningSandbox (KvmPlatform)
        if has_kvm {
            console.capture.clear();
            let t0 = Instant::now();
            let mut sb = RunningSandbox::launch_on_backend(
                PlatformBackend::Kvm,
                boot_from_elf(cold_elf.clone()),
            )
            .expect("launch kvm");
            let comp = sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("kvm exit");
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)));
            assert_eq!(comp.live_frames_after_teardown, 0);
            assert!(console.capture.text().contains("OK\n"));
            rvisor_kvm_inproc_ms.push(elapsed);
        }
    }

    // ---- Part B: Live 16 MiB guest Full/Delta snapshot + Pager lazy/warm restore
    //              and real unprivileged `runsc` 16 MiB checkpoint/restore on the EXACT same ELF ----
    let snap_elf =
        build_snapshot_bench_elf(SNAPSHOT_PAGES, DELTA_DIRTY_PAGES, P0_SLEEP_MS, P1_WAIT_MS);
    let ptrace_m = bench_rvisor_backend(PlatformBackend::Ptrace, "ptrace", &snap_elf, &console);
    let kvm_m = if has_kvm {
        Some(bench_rvisor_backend(
            PlatformBackend::Kvm,
            "kvm",
            &snap_elf,
            &console,
        ))
    } else {
        None
    };
    let runsc_ckpt: Result<RunscCheckpointMetrics, String> = match runsc {
        Some((ref runsc_bin, _)) => bench_runsc_checkpoint_restore(runsc_bin, &snap_elf),
        None => Err("runsc not installed".to_owned()),
    };

    println!();
    println!("=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===");
    println!(
        "trials={TRIALS}  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)"
    );
    if let Some((_, ref ver)) = runsc {
        let ckpt_mode = match &runsc_ckpt {
            Ok(_) => "unshare -Urm (OCI create/start/checkpoint/restore)".to_owned(),
            Err(reason) => format!("unavailable ({reason})"),
        };
        println!(
            "runsc_version={ver}  runsc_platform=systrap  runsc_ckpt_mode={ckpt_mode}  kvm_available={has_kvm}"
        );
    } else {
        println!("runsc_version=not_found  kvm_available={has_kvm}");
    }
    println!();
    println!(
        "| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |"
    );
    println!("|---|---|---|---|---|");
    let runsc_cold_cell = if runsc_ms.is_empty() {
        "n/a (runsc not installed)".into()
    } else {
        fmt_ms(&runsc_ms)
    };
    let kvm_cold_cell = if rvisor_kvm_inproc_ms.is_empty() {
        "n/a (no /dev/kvm)".into()
    } else {
        fmt_ms(&rvisor_kvm_inproc_ms)
    };
    println!(
        "| Cold start + 4 MiB init (subprocess) | {} | {} | {} | — |",
        fmt_ms(&native_ms),
        runsc_cold_cell,
        fmt_ms(&rvisor_cli_ms),
    );
    println!(
        "| Cold start + 4 MiB init (in-process warden) | — | — | {} | {} |",
        fmt_ms(&rvisor_ptrace_inproc_ms),
        kvm_cold_cell,
    );

    let native_ckpt_reason = "— (native Linux has no built-in snapshot)";
    let kvm_val = |f: fn(&BackendBenchMetrics) -> String| -> String {
        kvm_m
            .as_ref()
            .map(f)
            .unwrap_or_else(|| "n/a (no /dev/kvm)".into())
    };
    let runsc_val = |f: fn(&RunscCheckpointMetrics) -> String| -> String {
        match &runsc_ckpt {
            Ok(rm) => f(rm),
            Err(reason) => format!("— ({reason})"),
        }
    };
    let runsc_no_split_stw = match &runsc_ckpt {
        Ok(_) => "— (runsc checkpoint is synchronous STW; see total)".to_owned(),
        Err(reason) => format!("— ({reason})"),
    };
    let runsc_no_delta = match &runsc_ckpt {
        Ok(_) => "— (runsc has no incremental delta checkpoint)".to_owned(),
        Err(reason) => format!("— ({reason})"),
    };
    let runsc_no_clone = match &runsc_ckpt {
        Ok(_) => "— (runsc restore has no Clone epoch/RNG reseed)".to_owned(),
        Err(reason) => format!("— ({reason})"),
    };

    println!(
        "| Live 16 MiB Full snapshot STW pause | {native_ckpt_reason} | {runsc_no_split_stw} | {} | {} |",
        fmt_ms(&ptrace_m.full_stw_ms),
        kvm_val(|k| fmt_ms(&k.full_stw_ms)),
    );
    println!(
        "| Live 16 MiB Full snapshot total (STW+commit) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.checkpoint_ms)),
        fmt_ms(&ptrace_m.full_total_ms),
        kvm_val(|k| fmt_ms(&k.full_total_ms)),
    );
    println!(
        "| Live 16 MiB Delta (64 KiB dirty) STW pause | {native_ckpt_reason} | {runsc_no_delta} | {} | {} |",
        fmt_ms(&ptrace_m.delta_stw_ms),
        kvm_val(|k| fmt_ms(&k.delta_stw_ms)),
    );
    println!(
        "| Live 16 MiB Delta (64 KiB dirty) total | {native_ckpt_reason} | {runsc_no_delta} | {} | {} |",
        fmt_ms(&ptrace_m.delta_total_ms),
        kvm_val(|k| fmt_ms(&k.delta_total_ms)),
    );
    println!(
        "| Lazy/bg restore (`--background=true --detach` cmd return) | {native_ckpt_reason} | {} | — | — |",
        runsc_val(|r| fmt_ms(&r.restore_bg_cmd_ms)),
    );
    println!(
        "| Lazy/bg restore (time to RESUMED) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_bg_resumed_ms)),
        fmt_ms(&ptrace_m.cold_restore_ready_ms),
        kvm_val(|k| fmt_ms(&k.cold_restore_ready_ms)),
    );
    println!(
        "| Lazy/bg restore (full 16 MiB verify) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_bg_verified_ms)),
        fmt_ms(&ptrace_m.cold_restore_total_ms),
        kvm_val(|k| fmt_ms(&k.cold_restore_total_ms)),
    );
    println!(
        "| Warm demand-fault restore (preload / `--background=false` cmd) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_cmd_ms)),
        fmt_ms(&ptrace_m.warm_restore_preload_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_preload_ms)),
    );
    println!(
        "| Warm demand-fault restore (time to RESUMED) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_resumed_ms)),
        fmt_ms(&ptrace_m.warm_restore_ready_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_ready_ms)),
    );
    println!(
        "| Warm demand-fault restore (full 16 MiB verify) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_verified_ms)),
        fmt_ms(&ptrace_m.warm_restore_total_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_total_ms)),
    );
    println!(
        "| Warm bulk-map restore (preload+map / `--background=false` cmd) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_cmd_ms)),
        fmt_ms(&ptrace_m.warm_bulk_preload_ms),
        kvm_val(|k| fmt_ms(&k.warm_bulk_preload_ms)),
    );
    println!(
        "| Warm bulk-map restore (time to RESUMED) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_resumed_ms)),
        fmt_ms(&ptrace_m.warm_bulk_ready_ms),
        kvm_val(|k| fmt_ms(&k.warm_bulk_ready_ms)),
    );
    println!(
        "| Warm bulk-map restore (full 16 MiB verify) | {native_ckpt_reason} | {} | {} | {} |",
        runsc_val(|r| fmt_ms(&r.restore_eager_verified_ms)),
        fmt_ms(&ptrace_m.warm_bulk_total_ms),
        kvm_val(|k| fmt_ms(&k.warm_bulk_total_ms)),
    );
    println!(
        "| RestoreMode::Clone via PagerClient (to RESUMED) | {native_ckpt_reason} | {runsc_no_clone} | {} | {} |",
        fmt_ms(&ptrace_m.clone_ready_ms),
        kvm_val(|k| fmt_ms(&k.clone_ready_ms)),
    );
    println!(
        "| RestoreMode::Clone via PagerClient (16 MiB verify) | {native_ckpt_reason} | {runsc_no_clone} | {} | {} |",
        fmt_ms(&ptrace_m.clone_total_ms),
        kvm_val(|k| fmt_ms(&k.clone_total_ms)),
    );

    println!();
    match &runsc_ckpt {
        Ok(rm) => println!(
            "runsc_details:  ckpt_total={} B (checkpoint.img={} B, pages.img={} B, pages_meta.img={} B) fg_restore_exit0={}",
            rm.ckpt_total_bytes,
            rm.ckpt_img_bytes,
            rm.pages_img_bytes,
            rm.pages_meta_bytes,
            fmt_ms(&rm.restore_fg_exit0_ms),
        ),
        Err(reason) => println!("runsc_details:  unavailable ({reason})"),
    }
    println!(
        "discard_zero_pages={}",
        std::env::var_os("RVISOR_BENCH_KEEP_ZERO_PAGES").is_none()
    );
    for (label, m) in
        std::iter::once(("ptrace", &ptrace_m)).chain(kvm_m.as_ref().map(|k| ("kvm", k)))
    {
        println!(
            "{label}_capture (last trial): full_dirty_pages_scanned={} delta_dirty_pages_scanned={} memfd_committed_kib before_full={} after_full={} after_delta={}",
            m.full_scanned, m.delta_scanned, m.memfd_kib[0], m.memfd_kib[1], m.memfd_kib[2],
        );
    }
    println!(
        "ptrace_details: full_data={} B full_idx={} B delta_data={} B delta_idx={} B delta_dirty_pages={} delta_clean_reused={} cold_pages_faulted={} cold_blob_reads={} cold_pager_resolves={} cold_local_span_hits={} warm_demand_page_in={} warm_demand_pages_faulted={} warm_demand_cache_hits={} warm_demand_blob_reads={} warm_demand_rss_delta_kib={:.0} warm_bulk_pages_mapped={} warm_bulk_page_in={} warm_bulk_pages_faulted={} warm_bulk_cache_hits={} warm_bulk_blob_reads={} warm_bulk_rss_delta_kib={:.0}",
        ptrace_m.full_data_bytes,
        ptrace_m.full_index_bytes,
        ptrace_m.delta_data_bytes,
        ptrace_m.delta_index_bytes,
        ptrace_m.delta_dirty_pages,
        ptrace_m.delta_clean_reused,
        ptrace_m.cold_pages_faulted,
        ptrace_m.cold_blob_reads,
        ptrace_m.cold_pager_resolves,
        ptrace_m.cold_local_span_hits,
        ptrace_m.warm_page_in_calls,
        ptrace_m.warm_pages_faulted,
        ptrace_m.warm_cache_hits,
        ptrace_m.warm_blob_reads,
        stats_f64(&ptrace_m.warm_rss_delta_kib).0,
        ptrace_m.warm_bulk_pages_mapped,
        ptrace_m.warm_bulk_page_in_calls,
        ptrace_m.warm_bulk_pages_faulted,
        ptrace_m.warm_bulk_cache_hits,
        ptrace_m.warm_bulk_blob_reads,
        stats_f64(&ptrace_m.warm_bulk_rss_delta_kib).0,
    );
    if let Some(ref k) = kvm_m {
        println!(
            "kvm_details:    full_data={} B full_idx={} B delta_data={} B delta_idx={} B delta_dirty_pages={} delta_clean_reused={} cold_pages_faulted={} cold_blob_reads={} cold_pager_resolves={} cold_local_span_hits={} warm_demand_page_in={} warm_demand_pages_faulted={} warm_demand_cache_hits={} warm_demand_blob_reads={} warm_demand_rss_delta_kib={:.0} warm_bulk_pages_mapped={} warm_bulk_page_in={} warm_bulk_pages_faulted={} warm_bulk_cache_hits={} warm_bulk_blob_reads={} warm_bulk_rss_delta_kib={:.0}",
            k.full_data_bytes,
            k.full_index_bytes,
            k.delta_data_bytes,
            k.delta_index_bytes,
            k.delta_dirty_pages,
            k.delta_clean_reused,
            k.cold_pages_faulted,
            k.cold_blob_reads,
            k.cold_pager_resolves,
            k.cold_local_span_hits,
            k.warm_page_in_calls,
            k.warm_pages_faulted,
            k.warm_cache_hits,
            k.warm_blob_reads,
            stats_f64(&k.warm_rss_delta_kib).0,
            k.warm_bulk_pages_mapped,
            k.warm_bulk_page_in_calls,
            k.warm_bulk_pages_faulted,
            k.warm_bulk_cache_hits,
            k.warm_bulk_blob_reads,
            stats_f64(&k.warm_bulk_rss_delta_kib).0,
        );
    }
}
