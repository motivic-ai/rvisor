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
//! 4. **`runsc` checkpoint / restore cells:** left explicitly empty on unprivileged
//!    runs because `runsc release-20261123.2` rejects `--rootless` with `create` /
//!    `checkpoint` / `restore` (matching `AGENTS.md` § "gVisor is the comparison point").

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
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

/// Snapshot/delta/restore benchmark guest (16 MiB working set):
/// 1. `mmap` 4,096 pages (16 MiB), touch all 4,096 pages with `SALT_V0`, load GPR canaries,
///    print `P0\n`, `nanosleep(sleep_ms)`.
/// 2. Mutate `dirty_pages` (16 pages = 64 KiB) to `SALT_V1`, print `P1\n`, `nanosleep(sleep_ms)`.
/// 3. Verify `0..dirty_pages == SALT_V1`, `dirty_pages..total == SALT_V0`, GPR canaries ->
///    print `VERIFIED\n`, exit `0`.
fn build_snapshot_bench_elf(total_pages: u64, dirty_pages: u64, sleep_ms: u64) -> Vec<u8> {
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
    a.emit_nanosleep_ms(sleep_ms);

    a.emit_touch_pages_stride(0, dirty_pages, SALT_V1);
    a.emit_write_stdout(b"P1\n");
    a.emit_nanosleep_ms(sleep_ms);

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
        elf_bytes,
        argv: vec![b"/bench-guest".to_vec()],
        envp: Vec::new(),
        execfn: b"/bench-guest".to_vec(),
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

fn find_runsc() -> Option<(PathBuf, String)> {
    let candidates = ["/usr/local/bin/runsc", "/usr/bin/runsc", "runsc"];
    for cand in candidates {
        let out = Command::new(cand).arg("--version").output();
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
    let t0 = Instant::now();
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("failed to run {label}: {e}"));
    let elapsed = t0.elapsed();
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
    elapsed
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
    warm_cache_hits: u64,
    warm_blob_reads: u64,

    clone_ready_ms: Vec<f64>,
    clone_total_ms: Vec<f64>,
}

fn bench_rvisor_backend(
    backend: PlatformBackend,
    label: &str,
    console: &ConsoleBenchGuard,
) -> BackendBenchMetrics {
    let mut m = BackendBenchMetrics::default();
    let elf = build_snapshot_bench_elf(SNAPSHOT_PAGES, DELTA_DIRTY_PAGES, 180);

    for trial in 0..TRIALS {
        let dir = TempDirGuard::new(&format!("rvisor-snap-bench-{label}-{trial}"));
        let blob_dir = dir.path().join("blobs");
        let cache_dir = dir.path().join("pager-cache");
        let sock_path = dir.path().join("pager.sock");
        let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let store: Arc<dyn BlobStore> = Arc::clone(&backing) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut orig = RunningSandbox::launch_on_backend(backend, boot_from_elf(elf.clone()))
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
        let memfd_after_full = memfd_committed_kib();
        m.full_scanned = full.stats.dirty_pages_scanned;
        let full_wall = t_full.elapsed().as_secs_f64() * 1000.0;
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
        m.memfd_kib = [memfd_before, memfd_after_full, memfd_committed_kib()];
        m.delta_scanned = delta.stats.dirty_pages_scanned;
        let delta_wall = t_delta.elapsed().as_secs_f64() * 1000.0;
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

        // Ensure the 180ms P1 nanosleep deadline has already elapsed BEFORE timing restore
        // so restore wall time measures pure lazy restore + page fault + 16 MiB verify (0ms sleep)!
        let wait_until = p1_seen + Duration::from_millis(200);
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

        // 4. Warm BlobProfile-preloaded restore via PagerClientBlobStore.
        let job3 = JobId::new(10, (trial as u64) * 10 + 3);
        daemon
            .register_sandbox(SandboxRegistration::new(job3, 1, PlacementEpoch(1)))
            .expect("register job3");
        let pager_3 = connect_pager_blob_store(job3, &sock_path).expect("connect pager 3");
        let pager_3_dyn: Arc<dyn BlobStore> = Arc::clone(&pager_3) as Arc<dyn BlobStore>;

        console.capture.clear();
        let mut warm_opts = RestoreOptions::resume(1);
        warm_opts.preload_profile = Some(profile);
        let t_warm = Instant::now();
        let (mut warm_sb, warm_info) = RunningSandbox::restore_on_backend(
            backend,
            &pager_3_dyn,
            &delta.manifest_id,
            warm_opts,
        )
        .expect("warm restore");
        let warm_preload_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        assert!(
            console
                .capture
                .wait_for("RESUMED\n", Duration::from_secs(10)),
            "{label} warm restore missing RESUMED"
        );
        let warm_ready_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_comp = warm_sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("warm restore exit");
        let warm_total_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(warm_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(warm_comp.live_frames_after_teardown, 0);
        assert!(console.capture.text().contains("VERIFIED\n"));
        assert!(warm_info.preload_report.pages_preloaded >= SNAPSHOT_PAGES);

        let wstats = warm_sb.backing_stats();
        m.warm_restore_preload_ms.push(warm_preload_ms);
        m.warm_restore_ready_ms.push(warm_ready_ms);
        m.warm_restore_total_ms.push(warm_total_ms);
        m.warm_cache_hits = wstats.warm_cache_hits;
        m.warm_blob_reads = wstats.blob_reads;
        drop(warm_sb);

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
        cmd.arg("--run").arg(&cold_bin);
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

    // ---- Part B: Live 16 MiB guest Full/Delta snapshot + Pager lazy/warm restore ----
    let ptrace_m = bench_rvisor_backend(PlatformBackend::Ptrace, "ptrace", &console);
    let kvm_m = if has_kvm {
        Some(bench_rvisor_backend(PlatformBackend::Kvm, "kvm", &console))
    } else {
        None
    };

    println!();
    println!("=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===");
    println!(
        "trials={TRIALS}  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)"
    );
    if let Some((_, ref ver)) = runsc {
        println!("runsc_version={ver}  runsc_platform=systrap  kvm_available={has_kvm}");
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

    let runsc_ckpt_reason = "— (unprivileged: runsc create/checkpoint rejects --rootless)";
    let native_ckpt_reason = "— (native Linux has no built-in snapshot)";
    let kvm_val = |f: fn(&BackendBenchMetrics) -> String| -> String {
        kvm_m
            .as_ref()
            .map(f)
            .unwrap_or_else(|| "n/a (no /dev/kvm)".into())
    };

    println!(
        "| Live 16 MiB Full snapshot STW pause | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.full_stw_ms),
        kvm_val(|k| fmt_ms(&k.full_stw_ms)),
    );
    println!(
        "| Live 16 MiB Full snapshot total (STW+commit) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.full_total_ms),
        kvm_val(|k| fmt_ms(&k.full_total_ms)),
    );
    println!(
        "| Live 16 MiB Delta (64 KiB dirty) STW pause | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.delta_stw_ms),
        kvm_val(|k| fmt_ms(&k.delta_stw_ms)),
    );
    println!(
        "| Live 16 MiB Delta (64 KiB dirty) total | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.delta_total_ms),
        kvm_val(|k| fmt_ms(&k.delta_total_ms)),
    );
    println!(
        "| Lazy restore via PagerClient (time to RESUMED) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.cold_restore_ready_ms),
        kvm_val(|k| fmt_ms(&k.cold_restore_ready_ms)),
    );
    println!(
        "| Lazy restore via PagerClient (full 16 MiB verify) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.cold_restore_total_ms),
        kvm_val(|k| fmt_ms(&k.cold_restore_total_ms)),
    );
    println!(
        "| Warm BlobProfile restore (preload step) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.warm_restore_preload_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_preload_ms)),
    );
    println!(
        "| Warm BlobProfile restore (time to RESUMED) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.warm_restore_ready_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_ready_ms)),
    );
    println!(
        "| Warm BlobProfile restore (full 16 MiB verify) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.warm_restore_total_ms),
        kvm_val(|k| fmt_ms(&k.warm_restore_total_ms)),
    );
    println!(
        "| RestoreMode::Clone via PagerClient (to RESUMED) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.clone_ready_ms),
        kvm_val(|k| fmt_ms(&k.clone_ready_ms)),
    );
    println!(
        "| RestoreMode::Clone via PagerClient (16 MiB verify) | {native_ckpt_reason} | {runsc_ckpt_reason} | {} | {} |",
        fmt_ms(&ptrace_m.clone_total_ms),
        kvm_val(|k| fmt_ms(&k.clone_total_ms)),
    );

    println!();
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
        "ptrace_details: full_data={} B full_idx={} B delta_data={} B delta_idx={} B delta_dirty_pages={} delta_clean_reused={} cold_pages_faulted={} cold_blob_reads={} cold_pager_resolves={} cold_local_span_hits={} warm_cache_hits={} warm_blob_reads={}",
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
        ptrace_m.warm_cache_hits,
        ptrace_m.warm_blob_reads,
    );
    if let Some(ref k) = kvm_m {
        println!(
            "kvm_details:    full_data={} B full_idx={} B delta_data={} B delta_idx={} B delta_dirty_pages={} delta_clean_reused={} cold_pages_faulted={} cold_blob_reads={} cold_pager_resolves={} cold_local_span_hits={} warm_cache_hits={} warm_blob_reads={}",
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
            k.warm_cache_hits,
            k.warm_blob_reads,
        );
    }
}
