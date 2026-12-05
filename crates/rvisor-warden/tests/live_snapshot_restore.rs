#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! End-to-end live Linux x86-64 guest snapshot & lazy restore tests for `rvisor-warden`.
//!
//! Exercises the full storage + warden + snapshot + pager seam on real live x86-64
//! guest ELF64 binaries with ZERO `#[ignore]`:
//! 1. Live x86-64 guest (`mmap` 64 pages = 256 KiB, callee-saved GPRs, hardware XMM
//!    `xmm0`/`xmm7`/`xmm15` FXSAVE state, `nanosleep`) -> live STW `Full` snapshot ->
//!    kill original (`live_frames_after_teardown == 0`) -> lazy restore over a real
//!    `PagerDaemon` + `PagerClientBlobStore` (`rvisor-ring` shared-memory IPC) while
//!    recording a `BlobProfile` -> guest verifies every single byte + GPR + XMM and
//!    exits 0 -> third sandbox restored with `BlobProfile` warm preload achieving
//!    zero cold demand reads on the entire hot set.
//! 2. Multi-depth `Full -> Delta 1 -> Delta 2` live chain into `FamilyArenaStore`,
//!    proving Issue #100 parent-independent GC (`parent_manifest` absent from
//!    `IndexEnvelope::refs`), low delta write amplification, deleting ancestor
//!    manifests, and cleanly restoring `Delta 2` to verified exit 0.
//! 3. `RestoreMode::Clone` launching two independent diverging live clones with
//!    strictly bumped `sandbox_epoch` and distinct 32-byte `reseeded_rng_seed`s,
//!    plus live `KvmPlatform` snapshot & restore whenever `/dev/kvm` is accessible.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, FamilyArenaStore, FamilyId, IndexEnvelope, LocalDirStore};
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

// Distinct 64-bit GPR and 128-bit XMM canaries verified by the guest after restore.
const CANARY_RBX: u64 = 0x1122_3344_5566_7788;
const CANARY_R14: u64 = 0xCAFE_BABE_DEAD_BEEF;
const CANARY_R15: u64 = 0x0123_4567_89AB_CDEF;

const CANARY_XMM0_LO: u64 = 0x1011_1213_1415_1617;
const CANARY_XMM0_HI: u64 = 0x1819_1A1B_1C1D_1E1F;
const CANARY_XMM7_LO: u64 = 0x7071_7273_7475_7677;
const CANARY_XMM7_HI: u64 = 0x7879_7A7B_7C7D_7E7F;
const CANARY_XMM15_LO: u64 = 0xF0F1_F2F3_F4F5_F6F7;
const CANARY_XMM15_HI: u64 = 0xF8F9_FAFB_FCFD_FEFF;

// Page pattern salts for Full (V0), Delta 1 (V1), and Delta 2 (V2).
const SALT_V0: u64 = 0xA55A_0000_0000_0000;
const SALT_V1: u64 = 0x5AA5_1111_0000_0000;
const SALT_V2: u64 = 0xC33C_2222_0000_0000;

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

    fn wait_for_occurrences(&self, needle: &str, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if String::from_utf8_lossy(&g).matches(needle).count() >= count {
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

/// Serializes tests sharing the process-wide `LinuxHost` console sink and restores
/// the default sink on drop.
struct ConsoleTestGuard {
    capture: Arc<ConsoleCapture>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleTestGuard {
    fn install() -> Self {
        static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let lock = TEST_LOCK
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

impl Drop for ConsoleTestGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

// ============================================================================
// Pure-Rust x86-64 Static ELF64 Builder (zero external assembler / unsafe)
// ============================================================================

struct X86Asm {
    code: Vec<u8>,
    rodata: Vec<u8>,
    /// Patch points `(code_offset_of_disp32, rodata_offset)` resolved once layout is final.
    rodata_patches: Vec<(usize, usize)>,
    /// Patch points `(code_offset_of_disp32, target_label_idx)` for branches.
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

    fn add_rodata_bytes(&mut self, bytes: &[u8]) -> usize {
        // Align to 16 bytes so XMM loads are naturally aligned.
        while !self.rodata.len().is_multiple_of(16) {
            self.rodata.push(0);
        }
        let off = self.rodata.len();
        self.rodata.extend_from_slice(bytes);
        off
    }

    fn add_rodata_u128(&mut self, lo: u64, hi: u64) -> usize {
        let mut buf = [0u8; 16];
        buf[0..8].copy_from_slice(&lo.to_le_bytes());
        buf[8..16].copy_from_slice(&hi.to_le_bytes());
        self.add_rodata_bytes(&buf)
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

    fn movdqu_xmm_from_rodata(&mut self, xmm: u8, rodata_off: usize) {
        if xmm >= 8 {
            self.emit(&[0xF3, 0x44, 0x0F, 0x6F, ((xmm & 7) << 3) | 0x05]);
        } else {
            self.emit(&[0xF3, 0x0F, 0x6F, (xmm << 3) | 0x05]);
        }
        let patch_at = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.rodata_patches.push((patch_at, rodata_off));
    }

    fn movdqu_rsp_disp8_from_xmm(&mut self, disp8: u8, xmm: u8) {
        if xmm >= 8 {
            self.emit(&[0xF3, 0x44, 0x0F, 0x7F, 0x44 | ((xmm & 7) << 3), 0x24, disp8]);
        } else {
            self.emit(&[0xF3, 0x0F, 0x7F, 0x44 | (xmm << 3), 0x24, disp8]);
        }
    }

    fn jcc_rel32(&mut self, opcode2: u8, label: usize) {
        self.emit(&[0x0F, opcode2]);
        let patch_at = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.branch_patches.push((patch_at, label));
    }

    /// `lea reg, [rip + label]` (`reg < 8`).
    fn lea_label(&mut self, reg: u8, label: usize) {
        self.emit(&[0x48, 0x8D, 0x05 | (reg << 3)]);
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

    /// Emit `write(1, msg, msg.len())` (preserves rbx, rbp, r12..r15, xmm0..xmm15).
    fn emit_write_stdout(&mut self, msg: &[u8]) {
        let off = self.add_rodata_bytes(msg);
        self.mov_r64_imm64(0, 1); // rax = SYS_write
        self.mov_r64_imm64(7, 1); // rdi = fd 1
        self.lea_rsi_rodata(off); // rsi = msg
        self.mov_r64_imm64(2, msg.len() as u64); // rdx = len
        self.syscall();
    }

    /// Emit `nanosleep(Timespec { tv_sec, tv_nsec }, NULL)` (preserves rbx, rbp, r12..r15, xmm*).
    fn emit_nanosleep_ms(&mut self, ms: u64) {
        let tv_sec = ms / 1000;
        let tv_nsec = (ms % 1000) * 1_000_000;
        self.mov_r64_imm64(0, tv_nsec);
        self.emit(&[0x50]); // push rax (tv_nsec)
        self.mov_r64_imm64(0, tv_sec);
        self.emit(&[0x50]); // push rax (tv_sec)
        self.emit(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
        self.emit(&[0x31, 0xF6]); // xor esi, esi
        self.mov_r64_imm64(0, 35); // rax = SYS_nanosleep
        self.syscall();
        self.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
    }

    /// Emit `exit_group(code)` followed by `ud2`.
    fn emit_exit_group(&mut self, code: u64) {
        self.mov_r64_imm64(0, 231); // rax = SYS_exit_group
        self.mov_r64_imm64(7, code); // rdi = code
        self.syscall();
        self.emit(&[0x0F, 0x0B]); // ud2
    }

    /// Fill pages `[start_page .. end_page)` of the mmap buffer at `r12` with deterministic
    /// 64-bit word pattern `salt ^ (byte_offset_in_buf)`.
    /// Clobbers `rax`, `rcx`, `rdx`, `rsi`. Preserves `rbx`, `r12`, `r13`, `r14`, `r15`, `xmm*`.
    fn emit_fill_pages(&mut self, start_page: u64, end_page: u64, salt: u64) {
        let start_byte = start_page * (PAGE_SIZE as u64);
        let end_byte = end_page * (PAGE_SIZE as u64);
        self.mov_r64_imm64(1, start_byte); // rcx = byte_offset
        self.mov_r64_imm64(2, end_byte); // rdx = end_byte
        self.mov_r64_imm64(6, salt); // rsi = salt
        let loop_lbl = self.new_label();
        let done_lbl = self.new_label();
        self.bind_label(loop_lbl);
        self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
        self.jcc_rel32(0x83, done_lbl); // jae done
        self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
        self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
        self.emit(&[0x49, 0x89, 0x04, 0x0C]); // mov [r12 + rcx], rax
        self.emit(&[0x48, 0x83, 0xC1, 0x08]); // add rcx, 8
        self.jmp_rel32(loop_lbl);
        self.bind_label(done_lbl);
    }

    /// Verify every 8-byte word in pages `[start_page .. end_page)` at `r12` matches
    /// `salt ^ byte_offset`; jumps to `fail_lbl` on any mismatch.
    fn emit_verify_pages(&mut self, start_page: u64, end_page: u64, salt: u64, fail_lbl: usize) {
        let start_byte = start_page * (PAGE_SIZE as u64);
        let end_byte = end_page * (PAGE_SIZE as u64);
        self.mov_r64_imm64(1, start_byte); // rcx = byte_offset
        self.mov_r64_imm64(2, end_byte); // rdx = end_byte
        self.mov_r64_imm64(6, salt); // rsi = salt
        let loop_lbl = self.new_label();
        let done_lbl = self.new_label();
        self.bind_label(loop_lbl);
        self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
        self.jcc_rel32(0x83, done_lbl); // jae done
        self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
        self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
        self.emit(&[0x49, 0x39, 0x04, 0x0C]); // cmp [r12 + rcx], rax
        self.jcc_rel32(0x85, fail_lbl); // jne fail
        self.emit(&[0x48, 0x83, 0xC1, 0x08]); // add rcx, 8
        self.jmp_rel32(loop_lbl);
        self.bind_label(done_lbl);
    }

    /// Load distinct canaries into `rbx`, `r14`, `r15` and `xmm0`, `xmm7`, `xmm15`.
    fn emit_load_canaries(&mut self) {
        self.mov_r64_imm64(3, CANARY_RBX); // rbx
        self.mov_r64_imm64(14, CANARY_R14); // r14
        self.mov_r64_imm64(15, CANARY_R15); // r15
        let x0 = self.add_rodata_u128(CANARY_XMM0_LO, CANARY_XMM0_HI);
        let x7 = self.add_rodata_u128(CANARY_XMM7_LO, CANARY_XMM7_HI);
        let x15 = self.add_rodata_u128(CANARY_XMM15_LO, CANARY_XMM15_HI);
        self.movdqu_xmm_from_rodata(0, x0);
        self.movdqu_xmm_from_rodata(7, x7);
        self.movdqu_xmm_from_rodata(15, x15);
    }

    /// Verify `rbx`, `r14`, `r15`, `xmm0`, `xmm7`, `xmm15` against expected canaries.
    fn emit_verify_canaries(&mut self, fail_gpr: usize, fail_xmm: usize) {
        self.mov_r64_imm64(0, CANARY_RBX);
        self.emit(&[0x48, 0x39, 0xC3]); // cmp rbx, rax
        self.jcc_rel32(0x85, fail_gpr);
        self.mov_r64_imm64(0, CANARY_R14);
        self.emit(&[0x49, 0x39, 0xC6]); // cmp r14, rax
        self.jcc_rel32(0x85, fail_gpr);
        self.mov_r64_imm64(0, CANARY_R15);
        self.emit(&[0x49, 0x39, 0xC7]); // cmp r15, rax
        self.jcc_rel32(0x85, fail_gpr);

        // Spill xmm0, xmm7, xmm15 to stack (48 bytes) and compare all 6 qwords.
        self.emit(&[0x48, 0x83, 0xEC, 0x30]); // sub rsp, 48
        self.movdqu_rsp_disp8_from_xmm(0, 0);
        self.movdqu_rsp_disp8_from_xmm(16, 7);
        self.movdqu_rsp_disp8_from_xmm(32, 15);
        for (disp, expected) in [
            (0u8, CANARY_XMM0_LO),
            (8u8, CANARY_XMM0_HI),
            (16u8, CANARY_XMM7_LO),
            (24u8, CANARY_XMM7_HI),
            (32u8, CANARY_XMM15_LO),
            (40u8, CANARY_XMM15_HI),
        ] {
            self.emit(&[0x48, 0x8B, 0x44, 0x24, disp]); // mov rax, [rsp + disp]
            self.mov_r64_imm64(2, expected); // mov rdx, expected
            self.emit(&[0x48, 0x39, 0xD0]); // cmp rax, rdx
            self.jcc_rel32(0x85, fail_xmm);
        }
        self.emit(&[0x48, 0x83, 0xC4, 0x30]); // add rsp, 48
    }

    /// Emit `mmap(NULL, num_pages * 4096, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)`
    /// storing the resulting base pointer into `r12` and jumping to `fail_lbl` on error.
    fn emit_mmap_anon_to_r12(&mut self, num_pages: u64, fail_lbl: usize) {
        self.mov_r64_imm64(0, 9); // rax = SYS_mmap
        self.mov_r64_imm64(7, 0); // rdi = addr = NULL
        self.mov_r64_imm64(6, num_pages * (PAGE_SIZE as u64)); // rsi = len
        self.mov_r64_imm64(2, 3); // rdx = PROT_READ | PROT_WRITE
        self.mov_r64_imm64(10, 0x22); // r10 = MAP_PRIVATE | MAP_ANONYMOUS
        self.mov_r64_imm64(8, u64::MAX); // r8 = -1
        self.mov_r64_imm64(9, 0); // r9 = 0
        self.syscall();
        self.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
        self.jcc_rel32(0x88, fail_lbl); // js fail (negative errno)
        self.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax
    }

    /// Finalize into a minimal valid static `ET_EXEC` x86-64 ELF64 binary mapped at `0x400000`.
    fn build_elf64(mut self) -> Vec<u8> {
        const BASE_VADDR: u64 = 0x0040_0000;
        const CODE_OFFSET: usize = 0x1000;

        // Place rodata right after code, 16-byte aligned.
        let mut rodata_start = self.code.len();
        while !rodata_start.is_multiple_of(16) {
            self.code.push(0x90);
            rodata_start += 1;
        }

        // Resolve RIP-relative rodata patches (`target = rodata_start + rodata_off`, `next_rip = patch_at + 4`).
        for &(patch_at, rodata_off) in &self.rodata_patches {
            let target = (rodata_start + rodata_off) as i64;
            let next_rip = (patch_at + 4) as i64;
            let disp = i32::try_from(target - next_rip).expect("rodata disp32 fits");
            self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
        }

        // Resolve branch patches.
        for &(patch_at, label_id) in &self.branch_patches {
            let target = self.labels[label_id].expect("label must be bound") as i64;
            let next_rip = (patch_at + 4) as i64;
            let disp = i32::try_from(target - next_rip).expect("branch disp32 fits");
            self.code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
        }

        let payload_len = self.code.len() + self.rodata.len();
        let total_size = CODE_OFFSET + payload_len;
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

/// Build a live stateful x86-64 guest:
/// 1. `mmap`s `num_pages` anonymous pages, fills every 8-byte word with `SALT_V0 ^ byte_off`.
/// 2. Loads `rbx`, `r14`, `r15` and `xmm0`, `xmm7`, `xmm15` with canaries.
/// 3. Writes `"READY\n"` to stdout, sleeps `sleep_ms` via `nanosleep`.
/// 4. Verifies all `num_pages` pages + all GPRs + all XMMs (distinct non-zero exit on mismatch).
/// 5. Writes `"VERIFIED_OK\n"` and exits `0`.
fn build_single_phase_guest_elf(num_pages: u64, sleep_ms: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail_mmap = a.new_label();
    let fail_mem = a.new_label();
    let fail_gpr = a.new_label();
    let fail_xmm = a.new_label();

    a.emit_mmap_anon_to_r12(num_pages, fail_mmap);
    a.emit_fill_pages(0, num_pages, SALT_V0);
    a.emit_load_canaries();
    a.emit_write_stdout(b"READY\n");
    a.emit_nanosleep_ms(sleep_ms);

    a.emit_verify_canaries(fail_gpr, fail_xmm);
    a.emit_verify_pages(0, num_pages, SALT_V0, fail_mem);
    a.emit_write_stdout(b"VERIFIED_OK\n");
    a.emit_exit_group(0);

    a.bind_label(fail_mmap);
    a.emit_exit_group(10);
    a.bind_label(fail_mem);
    a.emit_exit_group(20);
    a.bind_label(fail_gpr);
    a.emit_exit_group(30);
    a.bind_label(fail_xmm);
    a.emit_exit_group(40);

    a.build_elf64()
}

/// Build a 3-phase guest exercising `Full -> Delta 1 -> Delta 2` live snapshots:
/// - Phase 0: `mmap` 64 pages, fill `0..64` with `SALT_V0`, load canaries, `"P0\n"`, `nanosleep`.
/// - Phase 1: mutate pages `0..8` to `SALT_V1`, `"P1\n"`, `nanosleep`.
/// - Phase 2: mutate pages `8..16` to `SALT_V2`, `"P2\n"`, `nanosleep`.
/// - Final: verify `0..8 == V1`, `8..16 == V2`, `16..64 == V0` + GPRs + XMMs -> `"DELTA_OK\n"`, exit `0`.
fn build_delta_chain_guest_elf(sleep_ms: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail_mmap = a.new_label();
    let fail_v1 = a.new_label();
    let fail_v2 = a.new_label();
    let fail_v0 = a.new_label();
    let fail_gpr = a.new_label();
    let fail_xmm = a.new_label();

    a.emit_mmap_anon_to_r12(64, fail_mmap);
    a.emit_fill_pages(0, 64, SALT_V0);
    a.emit_load_canaries();
    a.emit_write_stdout(b"P0\n");
    a.emit_nanosleep_ms(sleep_ms);

    a.emit_fill_pages(0, 8, SALT_V1);
    a.emit_write_stdout(b"P1\n");
    a.emit_nanosleep_ms(sleep_ms);

    a.emit_fill_pages(8, 16, SALT_V2);
    a.emit_write_stdout(b"P2\n");
    a.emit_nanosleep_ms(sleep_ms);

    a.emit_verify_canaries(fail_gpr, fail_xmm);
    a.emit_verify_pages(0, 8, SALT_V1, fail_v1);
    a.emit_verify_pages(8, 16, SALT_V2, fail_v2);
    a.emit_verify_pages(16, 64, SALT_V0, fail_v0);
    a.emit_write_stdout(b"DELTA_OK\n");
    a.emit_exit_group(0);

    a.bind_label(fail_mmap);
    a.emit_exit_group(10);
    a.bind_label(fail_v1);
    a.emit_exit_group(21);
    a.bind_label(fail_v2);
    a.emit_exit_group(22);
    a.bind_label(fail_v0);
    a.emit_exit_group(23);
    a.bind_label(fail_gpr);
    a.emit_exit_group(30);
    a.bind_label(fail_xmm);
    a.emit_exit_group(40);

    a.build_elf64()
}

fn boot_from_elf(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
    ResolvedColdBoot {
        rootfs: None,
        elf_bytes,
        argv: vec![b"/guest".to_vec()],
        envp: Vec::new(),
        execfn: b"/guest".to_vec(),
        tty: false,
    }
}

// ============================================================================
// Test 1: Live Full Snapshot -> Kill -> Lazy Restore via PagerClientBlobStore
//         (`rvisor-ring`) -> Record BlobProfile -> Warm Preload Restore
// ============================================================================

#[test]
fn live_x86_64_full_snapshot_pager_lazy_restore_and_blob_profile_warm_preload() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-snap-pager");
    let blob_dir = dir.path().join("blobs");
    let cache_dir = dir.path().join("pager-cache");
    let sock_path = dir.path().join("pager.sock");
    let backing = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
    let local_store: Arc<dyn BlobStore> = Arc::clone(&backing) as Arc<dyn BlobStore>;

    const NUM_PAGES: u64 = 64; // 256 KiB working set
    let elf = build_single_phase_guest_elf(NUM_PAGES, 400);
    let mut orig = RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch live x86-64");

    if !console.capture.wait_for("READY\n", Duration::from_secs(2)) {
        let comp = orig.recv_completion_timeout(Duration::from_millis(500));
        panic!(
            "guest never emitted READY; console={:?}; comp={comp:?}",
            console.capture.text()
        );
    }

    // 1. Take a live STW Full snapshot of the running guest.
    let job1 = JobId::new(1, 100);
    let snap = orig
        .snapshot_live(
            &local_store,
            CaptureOptions::durable_full(job1, HostArch::X86_64),
        )
        .expect("live Full snapshot");
    assert_eq!(snap.manifest.live_tasks.len(), 1);
    assert!(
        snap.stats.dirty_pages_committed >= NUM_PAGES,
        "expected >= {NUM_PAGES} dirty pages committed, got {}",
        snap.stats.dirty_pages_committed
    );

    // 2. Kill original sandbox completely and confirm zero leaked frames before restoring.
    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original sandbox terminates after SIGKILL");
    assert_eq!(
        orig_comp.live_frames_after_teardown, 0,
        "original sandbox leaked ExtentPool frames"
    );
    drop(orig);
    console.capture.clear();

    // 3. Start a real worker PagerDaemon backed by the LocalDirStore and connect via rvisor-ring!
    let daemon = PagerDaemon::new(
        PagerConfig::new(&cache_dir),
        Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
    )
    .expect("start PagerDaemon");
    daemon
        .bind_unix(&sock_path)
        .expect("bind PagerDaemon unix socket");

    let job2 = JobId::new(1, 200);
    daemon
        .register_sandbox(SandboxRegistration::new(job2, 1, PlacementEpoch(1)))
        .expect("register job2");
    let pager_store_2 = connect_pager_blob_store(job2, &sock_path).expect("connect job2 pager");
    let pager_dyn_2: Arc<dyn BlobStore> = Arc::clone(&pager_store_2) as Arc<dyn BlobStore>;

    // 4. Lazily restore sandbox #2 through PagerClientBlobStore while recording a BlobProfile.
    let mut restore_opts = RestoreOptions::resume(1);
    restore_opts.record_profile_key = Some("live-x86-64-stateful".into());
    let (mut restored_2, info_2) =
        RunningSandbox::restore_native(&pager_dyn_2, &snap.manifest_id, restore_opts)
            .expect("lazy restore via PagerClientBlobStore");
    assert_eq!(info_2.manifest_id, snap.manifest_id);
    assert_eq!(info_2.effective_job_id, job1);

    let comp_2 = restored_2
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("restored sandbox #2 should finish cleanly");
    assert_eq!(
        comp_2.result,
        Ok(TaskExit::GroupExited(0)),
        "restored guest verification failed! console={:?}",
        console.capture.text()
    );
    assert!(
        console.capture.text().contains("VERIFIED_OK\n"),
        "expected VERIFIED_OK marker, got {:?}",
        console.capture.text()
    );
    assert_eq!(
        comp_2.live_frames_after_teardown, 0,
        "restored sandbox #2 leaked ExtentPool frames"
    );

    let stats_2 = restored_2.backing_stats();
    assert!(
        stats_2.pages_faulted >= NUM_PAGES,
        "expected >= {NUM_PAGES} lazily faulted pages, got {stats_2:?}"
    );
    assert!(
        stats_2.blob_reads > 0,
        "cold lazy restore should issue pager reads, got {stats_2:?}"
    );
    let pstats_2 = pager_store_2.stats();
    assert!(
        pstats_2.pager_resolves > 0,
        "expected PagerDaemon ring IPC resolves, got {pstats_2:?}"
    );

    // 5. Finalize the recorded BlobProfile and restore sandbox #3 with warm preload!
    let profile = restored_2
        .finish_blob_profile()
        .expect("BlobProfile recorded");
    assert!(
        profile.total_bytes() >= NUM_PAGES * (PAGE_SIZE as u64),
        "expected BlobProfile covering >= 64 pages, got {} bytes",
        profile.total_bytes()
    );
    drop(restored_2);
    console.capture.clear();

    let job3 = JobId::new(1, 300);
    daemon
        .register_sandbox(SandboxRegistration::new(job3, 1, PlacementEpoch(1)))
        .expect("register job3");
    let pager_store_3 = connect_pager_blob_store(job3, &sock_path).expect("connect job3 pager");
    let pager_dyn_3: Arc<dyn BlobStore> = Arc::clone(&pager_store_3) as Arc<dyn BlobStore>;

    let mut warm_opts = RestoreOptions::resume(1);
    warm_opts.preload_profile = Some(profile);
    let (mut restored_3, info_3) =
        RunningSandbox::restore_native(&pager_dyn_3, &snap.manifest_id, warm_opts)
            .expect("warm-preloaded restore via PagerClientBlobStore");
    assert!(
        info_3.preload_report.pages_preloaded >= NUM_PAGES,
        "expected warm preload >= {NUM_PAGES} pages, got {:?}",
        info_3.preload_report
    );

    let comp_3 = restored_3
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("warm-preloaded sandbox #3 should finish cleanly");
    assert_eq!(
        comp_3.result,
        Ok(TaskExit::GroupExited(0)),
        "warm-preloaded guest failed! console={:?}",
        console.capture.text()
    );
    assert!(console.capture.text().contains("VERIFIED_OK\n"));
    assert_eq!(comp_3.live_frames_after_teardown, 0);

    let stats_3 = restored_3.backing_stats();
    assert!(
        info_3.preload_report.pages_bulk_mapped + stats_3.warm_cache_hits >= NUM_PAGES,
        "expected >= {NUM_PAGES} warm bulk-mapped or cache-hit pages, got preload={:?} stats={stats_3:?}",
        info_3.preload_report
    );
    assert_eq!(
        stats_3.blob_reads, 0,
        "warm-preloaded restore should incur ZERO cold demand blob reads on hot set, got {stats_3:?}"
    );

    drop(restored_3);
    drop(pager_dyn_3);
    drop(pager_store_3);
    drop(pager_dyn_2);
    drop(pager_store_2);
    daemon.shutdown();
}

// ============================================================================
// Test 2: Live Full -> Delta 1 -> Delta 2 into FamilyArenaStore,
//         Parent-Independent GC (Delete Ancestor Manifests!), Restore Delta 2
// ============================================================================

#[test]
fn live_x86_64_delta_chain_family_arena_and_parent_independent_gc() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-delta-chain");
    let arenas =
        Arc::new(FamilyArenaStore::open(dir.path().join("arenas")).expect("open FamilyArenaStore"));
    let family = FamilyId::new(42);
    let family_dir_store = arenas.family_store(family).expect("open family dir store");
    let overlay: Arc<dyn BlobStore> = arenas
        .overlay_store(family)
        .expect("open FamilyOverlayStore")
        as Arc<dyn BlobStore>;

    let elf = build_delta_chain_guest_elf(350);
    let mut orig = RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch delta guest");
    let job_id = JobId::new(2, 1);

    // Phase 0 -> Full snapshot
    assert!(
        console.capture.wait_for("P0\n", Duration::from_secs(5)),
        "missing P0: {:?}",
        console.capture.text()
    );
    let full = orig
        .snapshot_live(
            &overlay,
            CaptureOptions::durable_full(job_id, HostArch::X86_64),
        )
        .expect("Full snapshot at P0");
    assert_eq!(full.manifest.mode, SnapshotMode::Full);

    // Phase 1 -> Delta 1 snapshot (only 8 pages mutated!)
    assert!(
        console.capture.wait_for("P1\n", Duration::from_secs(5)),
        "missing P1: {:?}",
        console.capture.text()
    );
    let delta1 = orig
        .snapshot_live(
            &overlay,
            CaptureOptions::durable_delta(job_id, HostArch::X86_64),
        )
        .expect("Delta 1 snapshot at P1");
    assert_eq!(delta1.manifest.mode, SnapshotMode::Delta);
    assert_eq!(delta1.manifest.parent_manifest, Some(full.manifest_id));
    assert!(
        delta1.stats.memory_data_bytes_written < full.stats.memory_data_bytes_written / 2,
        "Delta 1 should write far fewer memory bytes than Full: delta1={} full={}",
        delta1.stats.memory_data_bytes_written,
        full.stats.memory_data_bytes_written
    );

    // Phase 2 -> Delta 2 snapshot (another 8 pages mutated!)
    assert!(
        console.capture.wait_for("P2\n", Duration::from_secs(5)),
        "missing P2: {:?}",
        console.capture.text()
    );
    let delta2 = orig
        .snapshot_live(
            &overlay,
            CaptureOptions::durable_delta(job_id, HostArch::X86_64),
        )
        .expect("Delta 2 snapshot at P2");
    assert_eq!(delta2.manifest.mode, SnapshotMode::Delta);
    assert_eq!(delta2.manifest.parent_manifest, Some(delta1.manifest_id));
    assert!(
        delta2.stats.memory_data_bytes_written < full.stats.memory_data_bytes_written / 2,
        "Delta 2 should write far fewer memory bytes than Full: delta2={} full={}",
        delta2.stats.memory_data_bytes_written,
        full.stats.memory_data_bytes_written
    );

    // Verify Issue #100 GC contract: ancestor manifest BlobIds are NOT in IndexEnvelope::refs!
    for (label, id, parent_id) in [
        ("delta1", delta1.manifest_id, full.manifest_id),
        ("delta2", delta2.manifest_id, delta1.manifest_id),
    ] {
        let raw = overlay.get(&id).expect("read manifest blob");
        let env = IndexEnvelope::decode(&raw).expect("decode manifest envelope");
        assert!(
            !env.refs.contains(&parent_id),
            "{label} IndexEnvelope::refs must NOT contain parent_manifest {parent_id:?} (Issue #100)"
        );
    }

    // Kill original sandbox cleanly.
    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("orig terminated");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);
    drop(orig);
    console.capture.clear();

    // Delete BOTH ancestor manifests (`full` and `delta1`) from the family store to prove
    // Delta 2 restores 100% independently of ancestor manifests!
    for ancestor in [full.manifest_id, delta1.manifest_id] {
        let deleted = family_dir_store
            .delete(&ancestor, None)
            .expect("delete ancestor manifest");
        assert!(deleted, "ancestor manifest {ancestor:?} should be deleted");
        assert!(
            family_dir_store
                .head(&ancestor)
                .expect("head after delete")
                .is_none(),
            "ancestor manifest {ancestor:?} should be absent after delete"
        );
    }

    // Restore Delta 2 and verify all 64 pages (`0..8==V1`, `8..16==V2`, `16..64==V0`) + GPRs + XMMs!
    let (mut restored, _) =
        RunningSandbox::restore_native(&overlay, &delta2.manifest_id, RestoreOptions::resume(1))
            .expect("restore Delta 2 after ancestor manifest deletion");

    let comp = restored
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("Delta 2 restored guest finishes");
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "Delta 2 verification failed! console={:?}",
        console.capture.text()
    );
    assert!(
        console.capture.text().contains("DELTA_OK\n"),
        "expected DELTA_OK, got {:?}",
        console.capture.text()
    );
    assert_eq!(comp.live_frames_after_teardown, 0);
}

// ============================================================================
// Test 3: Simultaneous Diverging Live Clones (S5b) + Live KVM Backend Check
// ============================================================================

#[test]
fn live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-clone-kvm");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let elf = build_single_phase_guest_elf(32, 300);
    let mut orig = RunningSandbox::launch_native(boot_from_elf(elf.clone())).expect("launch orig");
    assert!(console.capture.wait_for("READY\n", Duration::from_secs(5)));

    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(3, 1), HostArch::X86_64),
        )
        .expect("snapshot orig");
    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("orig terminated");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);
    drop(orig);
    console.capture.clear();

    // Restore TWO simultaneous independent clones from the same manifest!
    let (mut clone_a, info_a) = RunningSandbox::restore_native(
        &store,
        &snap.manifest_id,
        RestoreOptions::clone_sandbox(1, JobId::new(3, 10), Some("10.0.0.10/32".into())),
    )
    .expect("restore clone A");
    let (mut clone_b, info_b) = RunningSandbox::restore_native(
        &store,
        &snap.manifest_id,
        RestoreOptions::clone_sandbox(1, JobId::new(3, 11), Some("10.0.0.11/32".into())),
    )
    .expect("restore clone B");

    assert_eq!(info_a.effective_job_id, JobId::new(3, 10));
    assert_eq!(info_b.effective_job_id, JobId::new(3, 11));
    assert!(info_a.sandbox_epoch > snap.manifest.sandbox_epoch);
    assert!(info_b.sandbox_epoch > snap.manifest.sandbox_epoch);
    assert_ne!(
        info_a.reseeded_rng_seed.expect("clone A RNG seed"),
        info_b.reseeded_rng_seed.expect("clone B RNG seed")
    );

    let comp_a = clone_a
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("clone A completes");
    let comp_b = clone_b
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("clone B completes");
    assert_eq!(comp_a.result, Ok(TaskExit::GroupExited(0)));
    assert_eq!(comp_b.result, Ok(TaskExit::GroupExited(0)));
    assert_eq!(comp_a.live_frames_after_teardown, 0);
    assert_eq!(comp_b.live_frames_after_teardown, 0);
    assert!(
        console
            .capture
            .wait_for_occurrences("VERIFIED_OK\n", 2, Duration::from_secs(1)),
        "expected 2 VERIFIED_OK markers from parallel clones, got {:?}",
        console.capture.text()
    );

    // Optional live KvmPlatform verification whenever `/dev/kvm` is accessible on this host.
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
    {
        console.capture.clear();
        let mut kvm_orig =
            RunningSandbox::launch_on_backend(PlatformBackend::Kvm, boot_from_elf(elf))
                .expect("launch live KVM guest");
        assert!(
            console.capture.wait_for("READY\n", Duration::from_secs(5)),
            "KVM guest never emitted READY; console={:?}",
            console.capture.text()
        );
        let kvm_snap = kvm_orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(3, 99), HostArch::X86_64),
            )
            .expect("live KVM Full snapshot");
        let _ = kvm_orig.send_sigkill();
        let kvm_orig_comp = kvm_orig
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("KVM orig terminated");
        assert_eq!(kvm_orig_comp.live_frames_after_teardown, 0);
        drop(kvm_orig);
        console.capture.clear();

        let (mut kvm_restored, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Kvm,
            &store,
            &kvm_snap.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("restore live KVM guest");
        let kvm_comp = kvm_restored
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("restored KVM guest finishes");
        assert_eq!(
            kvm_comp.result,
            Ok(TaskExit::GroupExited(0)),
            "KVM restored guest failed! console={:?}",
            console.capture.text()
        );
        assert!(console.capture.text().contains("VERIFIED_OK\n"));
        assert_eq!(kvm_comp.live_frames_after_teardown, 0);
    }
}

// ============================================================================
// Test 4: Guest Exits During Phase 2 Commit -> Teardown Accounting Stays Exact
// ============================================================================

#[test]
fn live_x86_64_guest_exit_during_commit_reports_zero_live_frames() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-exit-during-commit");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let mut snapshots = 0;
    for (i, sleep_ms) in [1u64, 2, 3, 5, 8].into_iter().enumerate() {
        console.capture.clear();
        let elf = build_single_phase_guest_elf(256, sleep_ms);
        let mut sb = RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch guest");
        assert!(console.capture.wait_for("READY\n", Duration::from_secs(5)));
        let snap = sb.snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(4, i as u64 + 1), HostArch::X86_64),
        );
        snapshots += usize::from(snap.is_ok());
        let comp = sb
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("guest exits on its own");
        assert_eq!(
            comp.result,
            Ok(TaskExit::GroupExited(0)),
            "sleep {sleep_ms} ms"
        );
        assert_eq!(
            comp.live_frames_after_teardown,
            0,
            "sleep {sleep_ms} ms, snapshot ok: {}",
            snap.is_ok()
        );
    }
    assert!(snapshots > 0, "no snapshot overlapped a live guest");
}

// ============================================================================
// Test 5: Signal State Survives Resume and Clone (issue 268)
// ============================================================================

const SIG_ALT: u64 = 0x1000_0000;
const SIG_ALT_SIZE: u64 = 0x8000;
const SIG_DATA: u64 = SIG_ALT + SIG_ALT_SIZE;
const SIG_ACT: u64 = SIG_DATA + 0x1000;
const SIGUSR1_BIT: u64 = 1 << 9;

fn emit_store_u64(a: &mut X86Asm, addr: u64, value: u64) {
    a.mov_r64_imm64(7, addr);
    a.mov_r64_imm64(0, value);
    a.emit(&[0x48, 0x89, 0x07]); // mov [rdi], rax
}

fn emit_syscall4(a: &mut X86Asm, nr: u64, args: [u64; 4]) {
    for (reg, v) in [7u8, 6, 2, 10].into_iter().zip(args) {
        a.mov_r64_imm64(reg, v);
    }
    a.mov_r64_imm64(0, nr);
    a.syscall();
}

fn emit_jump_if_rax_nonzero(a: &mut X86Asm, fail: usize) {
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc_rel32(0x85, fail);
}

/// `rt_sigaction(signo, {handler, flags | SA_RESTORER, restorer, 0}, NULL, 8)`.
fn emit_sigaction(a: &mut X86Asm, signo: u64, handler: usize, flags: u64, restorer: usize) {
    a.lea_label(0, handler);
    a.mov_r64_imm64(7, SIG_ACT);
    a.emit(&[0x48, 0x89, 0x07]); // mov [rdi], rax
    a.mov_r64_imm64(0, flags | 0x0400_0000);
    a.emit(&[0x48, 0x89, 0x47, 8]); // mov [rdi + 8], rax
    a.lea_label(0, restorer);
    a.emit(&[0x48, 0x89, 0x47, 16]); // mov [rdi + 16], rax
    a.mov_r64_imm64(0, 0);
    a.emit(&[0x48, 0x89, 0x47, 24]); // mov [rdi + 24], rax
    emit_syscall4(a, 13, [signo, SIG_ACT, 0, 8]);
}

/// Jump to `fail` unless the qword at `addr` has every bit of `bits`.
fn emit_expect_bits(a: &mut X86Asm, addr: u64, bits: u64, fail: usize) {
    a.mov_r64_imm64(7, addr);
    a.emit(&[0x48, 0x8B, 0x07]); // mov rax, [rdi]
    a.mov_r64_imm64(1, bits);
    a.emit(&[0x48, 0x21, 0xC8]); // and rax, rcx
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x85, fail);
}

/// Guest that installs SIGTERM / SIGUSR1 / SIGUSR2 handlers and a `sigaltstack`,
/// blocks SIGUSR1 and leaves one pending, then raises SIGUSR2, whose handler
/// (on the alternate stack) prints `READY` and waits in `pause`. The SIGTERM
/// handler checks it runs on the alternate stack with `SS_ONSTACK`, that SIGUSR1
/// is still blocked and pending, unblocks it, checks its handler ran, opens 1100
/// fds (the guest raised `RLIMIT_NOFILE` to 4096 first), prints `TERM_OK` and exits 0.
fn build_signal_state_guest_elf() -> Vec<u8> {
    let mut a = X86Asm::new();
    let [h_term, h_usr1, h_usr2, restorer] = [(); 4].map(|()| a.new_label());
    let fails: Vec<usize> = (0..8).map(|_| a.new_label()).collect();
    let wait = a.new_label();

    a.mov_r64_imm64(0, 9); // mmap(SIG_ALT, .., RW, MAP_PRIVATE|MAP_ANONYMOUS|MAP_FIXED)
    a.mov_r64_imm64(7, SIG_ALT);
    a.mov_r64_imm64(6, SIG_ALT_SIZE + 0x2000);
    a.mov_r64_imm64(2, 3);
    a.mov_r64_imm64(10, 0x32);
    a.mov_r64_imm64(8, u64::MAX);
    a.mov_r64_imm64(9, 0);
    a.syscall();
    a.mov_r64_imm64(1, SIG_ALT);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x85, fails[0]);

    emit_store_u64(&mut a, SIG_DATA + 0x600, 4096);
    emit_store_u64(&mut a, SIG_DATA + 0x608, 4096);
    emit_syscall4(&mut a, 160, [7, SIG_DATA + 0x600, 0, 0]); // setrlimit(RLIMIT_NOFILE)
    emit_jump_if_rax_nonzero(&mut a, fails[1]);

    emit_store_u64(&mut a, SIG_DATA + 0x100, SIG_ALT);
    emit_store_u64(&mut a, SIG_DATA + 0x108, 0);
    emit_store_u64(&mut a, SIG_DATA + 0x110, SIG_ALT_SIZE);
    emit_syscall4(&mut a, 131, [SIG_DATA + 0x100, 0, 0, 0]); // sigaltstack
    emit_jump_if_rax_nonzero(&mut a, fails[1]);

    emit_sigaction(&mut a, 15, h_term, 0x0800_0000, restorer);
    emit_jump_if_rax_nonzero(&mut a, fails[1]);
    emit_sigaction(&mut a, 10, h_usr1, 0, restorer);
    emit_jump_if_rax_nonzero(&mut a, fails[1]);
    emit_sigaction(&mut a, 12, h_usr2, 0x0800_0000, restorer);
    emit_jump_if_rax_nonzero(&mut a, fails[1]);

    emit_store_u64(&mut a, SIG_DATA + 0x200, SIGUSR1_BIT);
    emit_syscall4(&mut a, 14, [0, SIG_DATA + 0x200, 0, 8]); // SIG_BLOCK SIGUSR1
    a.mov_r64_imm64(0, 39); // getpid
    a.syscall();
    a.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax
    for signo in [10u64, 12] {
        a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
        a.mov_r64_imm64(6, signo);
        a.mov_r64_imm64(0, 62); // kill
        a.syscall();
    }
    a.emit_exit_group(12);

    a.bind_label(h_usr2);
    a.emit_write_stdout(b"READY\n");
    a.bind_label(wait);
    a.mov_r64_imm64(0, 34); // pause
    a.syscall();
    a.jmp_rel32(wait);

    a.bind_label(h_term);
    a.emit(&[0x48, 0x89, 0xE0]); // mov rax, rsp
    a.mov_r64_imm64(1, SIG_ALT);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x82, fails[2]); // jb
    a.mov_r64_imm64(1, SIG_ALT + SIG_ALT_SIZE);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x83, fails[2]); // jae
    emit_syscall4(&mut a, 131, [0, SIG_DATA + 0x300, 0, 0]); // sigaltstack(NULL, &old)
    emit_expect_bits(&mut a, SIG_DATA + 0x308, 1, fails[3]); // SS_ONSTACK
    emit_syscall4(&mut a, 127, [SIG_DATA + 0x400, 8, 0, 0]); // rt_sigpending
    emit_expect_bits(&mut a, SIG_DATA + 0x400, SIGUSR1_BIT, fails[4]);
    emit_syscall4(&mut a, 14, [0, 0, SIG_DATA + 0x500, 8]); // current mask
    emit_expect_bits(&mut a, SIG_DATA + 0x500, SIGUSR1_BIT, fails[5]);
    emit_syscall4(&mut a, 14, [1, SIG_DATA + 0x200, 0, 8]); // SIG_UNBLOCK SIGUSR1
    emit_expect_bits(&mut a, SIG_DATA, 1, fails[6]);
    let open_more = a.new_label();
    a.mov_r64_imm64(13, 1100);
    a.bind_label(open_more);
    a.mov_r64_imm64(7, 1);
    a.mov_r64_imm64(0, 32); // dup(1)
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc_rel32(0x88, fails[7]); // js
    a.emit(&[0x49, 0xFF, 0xCD]); // dec r13
    a.jcc_rel32(0x85, open_more);
    a.emit_write_stdout(b"TERM_OK\n");
    a.emit_exit_group(0);

    a.bind_label(h_usr1);
    emit_store_u64(&mut a, SIG_DATA, 1);
    a.emit(&[0xC3]); // ret

    a.bind_label(restorer);
    a.mov_r64_imm64(0, 15); // rt_sigreturn
    a.syscall();

    for (i, &label) in fails.iter().enumerate() {
        a.bind_label(label);
        a.emit_exit_group(30 + i as u64);
    }
    a.build_elf64()
}

#[test]
fn live_x86_64_restore_keeps_handlers_mask_pending_signal_and_altstack() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-signal-state");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let mut cold = RunningSandbox::launch_native(boot_from_elf(build_signal_state_guest_elf()))
        .expect("launch guest");
    assert!(console.capture.wait_for("READY\n", Duration::from_secs(5)));
    cold.send_sigterm().expect("SIGTERM");
    let cold_comp = cold
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("cold guest exits");
    assert_eq!(
        cold_comp.result,
        Ok(TaskExit::GroupExited(0)),
        "console={:?}",
        console.capture.text()
    );
    drop(cold);
    console.capture.clear();

    let mut orig = RunningSandbox::launch_native(boot_from_elf(build_signal_state_guest_elf()))
        .expect("launch guest");
    assert!(
        console.capture.wait_for("READY\n", Duration::from_secs(5)),
        "console={:?}",
        console.capture.text()
    );
    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(5, 1), HostArch::X86_64),
        )
        .expect("snapshot");
    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original terminated");
    assert_eq!(
        orig_comp.result,
        Ok(TaskExit::Signaled {
            signo: 9,
            core_dump: false
        })
    );
    drop(orig);

    for options in [
        RestoreOptions::resume(1),
        RestoreOptions::clone_sandbox(1, JobId::new(5, 2), None),
    ] {
        console.capture.clear();
        let (mut restored, _) =
            RunningSandbox::restore_native(&store, &snap.manifest_id, options).expect("restore");
        std::thread::sleep(Duration::from_millis(50));
        restored.send_sigterm().expect("SIGTERM");
        let comp = restored
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("restored guest exits");
        assert_eq!(
            comp.result,
            Ok(TaskExit::GroupExited(0)),
            "console={:?}",
            console.capture.text()
        );
        assert!(console.capture.text().contains("TERM_OK\n"));
        assert_eq!(comp.live_frames_after_teardown, 0);
    }
}

// ============================================================================
// Test 6: A Snapshot That Ends the Sandbox Never Lets the Guest Run On (issue 257)
// ============================================================================

/// Guest that writes `.` every millisecond for ever.
fn build_ticker_guest_elf() -> Vec<u8> {
    let mut a = X86Asm::new();
    let tick = a.new_label();
    a.bind_label(tick);
    a.emit_write_stdout(b".");
    a.emit_nanosleep_ms(1);
    a.jmp_rel32(tick);
    a.build_elf64()
}

#[test]
fn live_x86_64_snapshot_and_end_keeps_the_guest_stopped_through_commit() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-snapshot-and-end");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));
    let ticks = || console.capture.text().len();
    let options = || CaptureOptions::durable_full(JobId::new(6, 1), HostArch::X86_64);

    let mut sb =
        RunningSandbox::launch_native(boot_from_elf(build_ticker_guest_elf())).expect("launch");
    assert!(console.capture.wait_for(".", Duration::from_secs(5)));
    sb.snapshot_live(&store, options()).expect("snapshot_live");
    let after_live = ticks();
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        ticks() > after_live,
        "the guest runs on after snapshot_live"
    );

    let mut seen = None;
    let snap = sb
        .snapshot_and_end(&store, options(), &mut |_| {
            let settle_deadline = Instant::now() + Duration::from_secs(1);
            let mut at_commit = ticks();
            while Instant::now() < settle_deadline {
                std::thread::sleep(Duration::from_millis(20));
                let next = ticks();
                if next == at_commit {
                    break;
                }
                at_commit = next;
            }
            std::thread::sleep(Duration::from_millis(100));
            seen = Some((at_commit, ticks()));
            true
        })
        .expect("snapshot_and_end");
    let comp = sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("the ended guest exits");
    assert_eq!(
        comp.result,
        Ok(TaskExit::Signaled {
            signo: 9,
            core_dump: false
        })
    );
    let (at_commit, after_hold) = seen.expect("end ran");
    assert_eq!(at_commit, after_hold, "the guest ran while held");
    assert_eq!(ticks(), after_hold, "the guest ran after the commit");
    drop(sb);

    console.capture.clear();
    let (mut resumed, _) =
        RunningSandbox::restore_native(&store, &snap.manifest_id, RestoreOptions::resume(1))
            .expect("resume the ended snapshot");
    assert!(console.capture.wait_for("..", Duration::from_secs(5)));
    let _ = resumed.send_sigkill();
    let comp = resumed
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("resumed guest exits");
    assert_eq!(comp.live_frames_after_teardown, 0);
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[test]
fn live_x86_64_cli_snapshot_roundtrip_subcommand() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    use rvisor_blob::ColdBootSpec;
    use rvisor_protocol::{
        Attempt, BlobId, ExitReason, FrameHeader, RuntimeControlMessage, RuntimeSnapshot,
        RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeTerminate,
        SnapshotMode as ProtoSnapshotMode, SnapshotParts as ProtoSnapshotParts, SpawnMode,
    };

    const WAIT: Duration = Duration::from_secs(60);

    fn spawn_control(
        dir: &Path,
        name: &str,
        blob_dir: &Path,
    ) -> (ChildGuard, UnixStream, PathBuf, PathBuf) {
        let sock = dir.join(format!("{name}.sock"));
        let stdout = dir.join(format!("{name}.out"));
        let stderr = dir.join(format!("{name}.err"));
        let child = ChildGuard(
            Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
                .arg("--control-socket")
                .arg(&sock)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--exit-journal")
                .arg(dir.join(format!("{name}.exit")))
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).expect("create stdout file"))
                .stderr(fs::File::create(&stderr).expect("create stderr file"))
                .spawn()
                .expect("spawn rvisor-warden --control-socket"),
        );
        let deadline = Instant::now() + WAIT;
        let conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!(
                    "warden {name} never bound control socket: {e}; stderr={}",
                    fs::read_to_string(&stderr).unwrap_or_default()
                ),
            }
        };
        conn.set_read_timeout(Some(WAIT)).expect("set read timeout");
        (child, conn, stdout, stderr)
    }

    fn send_msg(conn: &mut UnixStream, msg: &RuntimeControlMessage, corr: u64) {
        let frame = msg.encode_frame(corr).expect("encode warden frame");
        conn.write_all(&frame).expect("write warden frame");
    }

    fn recv_msg(conn: &mut UnixStream, stderr: &Path) -> (u64, RuntimeControlMessage) {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        conn.read_exact(&mut hdr).unwrap_or_else(|e| {
            panic!(
                "read warden header: {e}; stderr={}",
                fs::read_to_string(stderr).unwrap_or_default()
            )
        });
        let h = FrameHeader::decode(&hdr).expect("decode header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read frame payload");
        let (h, msg) = RuntimeControlMessage::decode_frame(&frame).expect("decode frame");
        (h.correlation_id, msg)
    }

    fn wait_exit(child: &mut ChildGuard, stderr: &Path) {
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.0.try_wait().expect("try_wait rvisor-warden") {
                break status;
            }
            assert!(Instant::now() < deadline, "rvisor-warden exceeded 60 s");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "rvisor-warden failed: status={status} stderr={}",
            fs::read_to_string(stderr).unwrap_or_default()
        );
    }

    let dir = TempDirGuard::new("rvisor-cli-snap-roundtrip");
    let blob_dir = dir.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");
    let (image, _) = store
        .put_data(&build_single_phase_guest_elf(32, 2_000))
        .expect("store guest ELF");
    let (spec_blob, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["guest_snap".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .expect("store cold boot spec");

    let job_id = JobId::new(1, 42);
    let (mut w1, mut conn1, out1, err1) = spawn_control(dir.path(), "orig", &blob_dir);
    send_msg(
        &mut conn1,
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    assert_eq!(
        recv_msg(&mut conn1, &err1),
        (1, RuntimeControlMessage::Ready)
    );

    let ready_deadline = Instant::now() + WAIT;
    loop {
        if fs::read_to_string(&out1)
            .unwrap_or_default()
            .contains("READY\n")
        {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "timed out waiting for READY; stderr={}",
            fs::read_to_string(&err1).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    send_msg(
        &mut conn1,
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: ProtoSnapshotMode::Fork,
            parts: ProtoSnapshotParts::FS_AND_MEMORY,
        }),
        2,
    );
    let manifest = match recv_msg(&mut conn1, &err1) {
        (2, RuntimeControlMessage::SnapshotCommitted(done)) => {
            assert_eq!(done.captured_parts, ProtoSnapshotParts::FS_AND_MEMORY);
            assert!(!done.manifest.is_zero(), "manifest must be non-zero");
            done.manifest
        }
        other => panic!("expected SnapshotCommitted, got {other:?}"),
    };
    send_msg(
        &mut conn1,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        99,
    );
    wait_exit(&mut w1, &err1);

    let (mut w2, mut conn2, out2, err2) = spawn_control(dir.path(), "restored", &blob_dir);
    send_msg(
        &mut conn2,
        &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            manifest,
            spec_blob: BlobId::ZERO,
            mode: SpawnMode::Resume,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    assert_eq!(
        recv_msg(&mut conn2, &err2),
        (1, RuntimeControlMessage::Ready)
    );

    let rec = loop {
        if let (_, RuntimeControlMessage::Exited(rec)) = recv_msg(&mut conn2, &err2) {
            break rec;
        }
    };
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
    wait_exit(&mut w2, &err2);
    let stdout2 = fs::read_to_string(&out2).expect("read restored stdout");
    assert!(
        stdout2.contains("VERIFIED_OK\n"),
        "restored guest did not print VERIFIED_OK: stdout={stdout2:?}"
    );
}

#[test]
fn live_x86_64_warm_bulk_map_resume_clone_cow_sparse_and_delta() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-warm-bulk-map");
    let blob_dir = dir.path().join("blobs");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
    {
        backends.push(PlatformBackend::Kvm);
    }

    const NUM_PAGES: u64 = 64;
    let elf_single = build_single_phase_guest_elf(NUM_PAGES, 250);

    for (b_idx, &backend) in backends.iter().enumerate() {
        // 1. Launch, snapshot Full, record BlobProfile via cold restore.
        console.capture.clear();
        let mut orig =
            RunningSandbox::launch_on_backend(backend, boot_from_elf(elf_single.clone()))
                .unwrap_or_else(|e| panic!("launch {backend:?}: {e}"));
        assert!(
            console.capture.wait_for("READY\n", Duration::from_secs(5)),
            "{backend:?} missing READY"
        );
        let snap = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(
                    JobId::new(70, b_idx as u64 * 10 + 1),
                    HostArch::X86_64,
                ),
            )
            .expect("live Full snapshot");
        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("orig exit");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);
        drop(orig);

        console.capture.clear();
        let mut cold_opts = RestoreOptions::resume(1);
        cold_opts.record_profile_key = Some(format!("bulk-map-{backend:?}"));
        let (mut cold_sb, _) =
            RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, cold_opts)
                .expect("cold restore");
        let cold_comp = cold_sb
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("cold exit");
        assert_eq!(cold_comp.result, Ok(TaskExit::GroupExited(0)));
        assert_eq!(cold_comp.live_frames_after_teardown, 0);
        let full_profile = cold_sb.finish_blob_profile().expect("BlobProfile");
        drop(cold_sb);

        // 2. Warm bulk-map Resume: expect >= 64 bulk-mapped pages, 0 page_in_calls, 0 blob_reads!
        console.capture.clear();
        let mut warm_opts = RestoreOptions::resume(1);
        warm_opts.preload_profile = Some(full_profile.clone());
        warm_opts.bulk_map_preloaded = true;
        let (mut warm_sb, warm_info) =
            RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, warm_opts)
                .expect("warm bulk-map resume");
        assert!(
            warm_info.preload_report.pages_bulk_mapped >= NUM_PAGES,
            "{backend:?} expected >= {NUM_PAGES} bulk-mapped pages, got {:?}",
            warm_info.preload_report
        );
        let warm_comp = warm_sb
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("warm bulk-map exit");
        assert_eq!(
            warm_comp.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?} warm bulk-map failed: {:?}",
            console.capture.text()
        );
        assert!(console.capture.text().contains("VERIFIED_OK\n"));
        assert_eq!(warm_comp.live_frames_after_teardown, 0);
        let wstats = warm_sb.backing_stats();
        assert_eq!(
            wstats.page_in_calls, 0,
            "{backend:?} warm bulk-map full profile should incur 0 page_in_calls, got {wstats:?}"
        );
        assert_eq!(wstats.blob_reads, 0);
        drop(warm_sb);

        // 3. Warm bulk-map Clone: verify epoch bump, RNG reseed, 0 page_in_calls, 0 leaks.
        console.capture.clear();
        let mut clone_opts = RestoreOptions::clone_sandbox(
            1,
            JobId::new(70, b_idx as u64 * 10 + 2),
            Some("10.70.0.2/32".into()),
        );
        clone_opts.preload_profile = Some(full_profile.clone());
        clone_opts.bulk_map_preloaded = true;
        let (mut clone_sb, clone_info) =
            RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, clone_opts)
                .expect("warm bulk-map clone");
        assert!(clone_info.preload_report.pages_bulk_mapped >= NUM_PAGES);
        assert!(clone_info.reseeded_rng_seed.is_some());
        let clone_comp = clone_sb
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("clone exit");
        assert_eq!(clone_comp.result, Ok(TaskExit::GroupExited(0)));
        assert!(console.capture.text().contains("VERIFIED_OK\n"));
        assert_eq!(clone_comp.live_frames_after_teardown, 0);
        assert_eq!(clone_sb.backing_stats().page_in_calls, 0);
        drop(clone_sb);

        // 4. Partial/sparse BlobProfile budget (only 32 pages preloaded): preloaded subset
        //    bulk-maps, remaining pages still demand-fault accurately!
        console.capture.clear();
        let mut partial_opts = RestoreOptions::resume(1);
        partial_opts.preload_profile = Some(full_profile);
        partial_opts.preload_budget_bytes = 32 * PAGE_SIZE;
        partial_opts.bulk_map_preloaded = true;
        let (mut partial_sb, partial_info) =
            RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, partial_opts)
                .expect("partial warm bulk-map restore");
        assert!(partial_info.preload_report.pages_bulk_mapped > 0);
        assert!(partial_info.preload_report.pages_bulk_mapped <= 32);
        let partial_comp = partial_sb
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("partial exit");
        assert_eq!(partial_comp.result, Ok(TaskExit::GroupExited(0)));
        assert!(console.capture.text().contains("VERIFIED_OK\n"));
        assert_eq!(partial_comp.live_frames_after_teardown, 0);
        assert!(
            partial_sb.backing_stats().page_in_calls > 0,
            "{backend:?} non-preloaded pages must demand-fault"
        );
        drop(partial_sb);
    }

    // 5. Post-restore CoW writes + subsequent live Delta snapshot on a warm bulk-mapped guest!
    let delta_elf = build_delta_chain_guest_elf(250);
    console.capture.clear();
    let mut orig_d =
        RunningSandbox::launch_native(boot_from_elf(delta_elf)).expect("launch delta-chain guest");
    assert!(console.capture.wait_for("P0\n", Duration::from_secs(5)));
    let snap0 = orig_d
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(71, 1), HostArch::X86_64),
        )
        .expect("snap0");
    let _ = orig_d.send_sigkill();
    let comp0 = orig_d
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("orig_d exit");
    assert_eq!(comp0.live_frames_after_teardown, 0);
    drop(orig_d);

    // Record BlobProfile for snap0.
    console.capture.clear();
    let mut rec_opts = RestoreOptions::resume(1);
    rec_opts.record_profile_key = Some("delta-cow-bulk".into());
    let (mut rec_sb, _) =
        RunningSandbox::restore_native(&store, &snap0.manifest_id, rec_opts).expect("rec restore");
    let rec_comp = rec_sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("rec exit");
    assert_eq!(rec_comp.result, Ok(TaskExit::GroupExited(0)));
    let delta_profile = rec_sb.finish_blob_profile().expect("delta BlobProfile");
    drop(rec_sb);

    // Warm bulk-map restore snap0 -> guest wakes up, CoW-writes pages 0..8 with SALT_V1 -> P1!
    console.capture.clear();
    let mut warm_d_opts = RestoreOptions::resume(1);
    warm_d_opts.preload_profile = Some(delta_profile.clone());
    warm_d_opts.bulk_map_preloaded = true;
    let (mut warm_d_sb, warm_d_info) =
        RunningSandbox::restore_native(&store, &snap0.manifest_id, warm_d_opts)
            .expect("warm bulk-map delta restore");
    assert!(warm_d_info.preload_report.pages_bulk_mapped >= 64);
    assert!(
        console.capture.wait_for("P1\n", Duration::from_secs(5)),
        "warm bulk-map guest missing P1 after CoW writes"
    );
    let snap1 = warm_d_sb
        .snapshot_live(
            &store,
            CaptureOptions::durable_delta(JobId::new(71, 1), HostArch::X86_64),
        )
        .expect("subsequent live Delta after warm bulk-map");
    assert!(
        snap1.stats.dirty_pages_committed >= 8 && snap1.stats.dirty_pages_committed < 32,
        "subsequent Delta should commit CoW-written pages without re-uploading all 64 pages: {:?}",
        snap1.stats
    );
    let _ = warm_d_sb.send_sigkill();
    let warm_d_comp = warm_d_sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("warm_d exit");
    assert_eq!(warm_d_comp.live_frames_after_teardown, 0);
    drop(warm_d_sb);

    // Restore snap1 with warm bulk-map Clone -> guest mutates 8..16 to SALT_V2 and verifies ALL 64 pages!
    console.capture.clear();
    let mut clone_d_opts =
        RestoreOptions::clone_sandbox(1, JobId::new(71, 2), Some("10.71.0.2/32".into()));
    clone_d_opts.preload_profile = Some(delta_profile);
    clone_d_opts.bulk_map_preloaded = true;
    let (mut clone_d_sb, _) =
        RunningSandbox::restore_native(&store, &snap1.manifest_id, clone_d_opts)
            .expect("clone from post-bulk-map Delta");
    let clone_d_comp = clone_d_sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("clone_d exit");
    assert_eq!(
        clone_d_comp.result,
        Ok(TaskExit::GroupExited(0)),
        "post-bulk-map Delta clone failed: {:?}",
        console.capture.text()
    );
    assert!(console.capture.text().contains("DELTA_OK\n"));
    assert_eq!(clone_d_comp.live_frames_after_teardown, 0);
}

// ============================================================================
// Test 7: Live Snapshot Racing a Rapidly Exiting Guest (Issue #483)
// ============================================================================

/// Minimal guest that allocates `pages` pages, touches them, optionally sleeps
/// `sleep_ms` ms, and exits 0.
fn build_quick_exit_guest_elf(pages: u64, sleep_ms: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail = a.new_label();
    a.emit_mmap_anon_to_r12(pages, fail);
    a.emit_fill_pages(0, pages, SALT_V0);
    if sleep_ms > 0 {
        a.emit_nanosleep_ms(sleep_ms);
    }
    a.emit_exit_group(0);
    a.bind_label(fail);
    a.emit_exit_group(99);
    a.build_elf64()
}

#[test]
fn live_x86_64_snapshot_racing_exiting_guest_never_returns_invalid_address_space() {
    use rvisor_warden::error::WardenError;

    let _console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-exit-race");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    // Sweep sleep durations (0..=4 ms) and interleave `snapshot_live` and
    // `snapshot_and_end` across 25 iterations so snapshots land before, during,
    // and right after `Kernel::finish_task` releases the guest's address space.
    for iter in 0..25u64 {
        let sleep_ms = iter % 5;
        let elf = build_quick_exit_guest_elf(8, sleep_ms);
        let mut sb =
            RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch quick-exit guest");
        if iter % 3 == 0 {
            std::thread::sleep(Duration::from_micros((iter % 7) * 500));
        }

        let opts = CaptureOptions::durable_delta(JobId::new(483, iter + 1), HostArch::X86_64);
        let res = if iter % 5 == 4 {
            sb.snapshot_and_end(&store, opts, &mut |_| true)
        } else {
            sb.snapshot_live(&store, opts)
        };
        match res {
            Ok(_) | Err(WardenError::SandboxExited) => {}
            Err(other) => {
                panic!("iter {iter} (sleep_ms={sleep_ms}): unexpected snapshot error: {other:?}")
            }
        }

        let comp = sb
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("quick-exit guest completes");
        assert_eq!(
            comp.live_frames_after_teardown, 0,
            "iter {iter}: leaked frames on teardown"
        );
    }
}

// ============================================================================
// Test 8: Restored / Cloned Guests Read Effective JobId at /run/rvisor/meta/job_id
// ============================================================================

/// Guest that prints `READY\n`, sleeps 300 ms so the host can snapshot it while
/// the VFS is clean, then reads `/run/rvisor/meta/job_id` and prints `JOB=<id>`.
fn build_job_id_reader_guest_elf() -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail = a.new_label();
    a.emit_write_stdout(b"READY\n");
    a.emit_nanosleep_ms(300);

    // openat(AT_FDCWD, "/run/rvisor/meta/job_id\0", O_RDONLY, 0)
    let path_off = a.add_rodata_bytes(b"/run/rvisor/meta/job_id\0");
    a.mov_r64_imm64(0, 257); // rax = SYS_openat
    a.mov_r64_imm64(7, -100i64 as u64); // rdi = AT_FDCWD
    a.lea_rsi_rodata(path_off); // rsi = pathname
    a.mov_r64_imm64(2, 0); // rdx = O_RDONLY
    a.mov_r64_imm64(10, 0); // r10 = mode
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc_rel32(0x88, fail); // js fail
    a.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax

    // read(r12, rsp, 64)
    a.emit(&[0x48, 0x83, 0xEC, 0x40]); // sub rsp, 64
    a.mov_r64_imm64(0, 0); // rax = SYS_read
    a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
    a.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
    a.mov_r64_imm64(2, 64); // rdx = 64
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc_rel32(0x8E, fail); // jle fail
    a.emit(&[0x49, 0x89, 0xC5]); // mov r13, rax

    a.emit_write_stdout(b"JOB=");
    // write(1, rsp, r13)
    a.mov_r64_imm64(0, 1); // rax = SYS_write
    a.mov_r64_imm64(7, 1); // rdi = stdout
    a.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
    a.emit(&[0x4C, 0x89, 0xEA]); // mov rdx, r13
    a.syscall();

    // close(r12)
    a.mov_r64_imm64(0, 3); // rax = SYS_close
    a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
    a.syscall();
    a.emit(&[0x48, 0x83, 0xC4, 0x40]); // add rsp, 64
    a.emit_exit_group(0);

    a.bind_label(fail);
    a.emit_exit_group(1);
    a.build_elf64()
}

#[test]
fn live_x86_64_restored_and_cloned_guests_read_effective_job_id() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-restore-job-id");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let orig_job = JobId::new(7, 42);
    let mut sb = RunningSandbox::launch_native(boot_from_elf(build_job_id_reader_guest_elf()))
        .expect("launch");
    assert!(console.capture.wait_for("READY\n", Duration::from_secs(5)));
    let snap = sb
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(orig_job, HostArch::X86_64),
        )
        .expect("snapshot_live");
    let _ = sb.send_sigkill();
    let comp = sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original exits");
    assert_eq!(comp.live_frames_after_teardown, 0);
    drop(sb);

    // Resume preserves the captured job_id (7:42), and Clone exposes the new job_id (9:99).
    let clone_job = JobId::new(9, 99);
    for (options, expected_line) in [
        (RestoreOptions::resume(1), "JOB=job-003g00000000001a\n"),
        (
            RestoreOptions::clone_sandbox(1, clone_job, None),
            "JOB=job-004g000000000033\n",
        ),
    ] {
        console.capture.clear();
        let (mut restored, info) =
            RunningSandbox::restore_native(&store, &snap.manifest_id, options).expect("restore");
        let comp = restored
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("restored guest exits");
        let out = console.capture.text();
        assert_eq!(
            comp.result,
            Ok(TaskExit::GroupExited(0)),
            "expected exit 0, console={out:?}, effective_job_id={:?}",
            info.effective_job_id
        );
        assert!(
            out.contains(expected_line),
            "expected {expected_line:?} in console={out:?}"
        );
        assert_eq!(comp.live_frames_after_teardown, 0);
    }
}

#[test]
fn live_x86_64_snapshot_restore_preserves_guest_cpu_and_rejects_incompatible() {
    use rvisor_warden::cpu_snapshot::capture_host_guest_cpu;
    use rvisor_warden::error::WardenError;
    use rvisor_warden_snapshot::{GuestCpuFeatures, SnapshotError};

    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-restore-guest-cpu");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let host_guest_cpu = capture_host_guest_cpu().expect("linux x86_64 captures guest_cpu");
    let GuestCpuFeatures::X86_64(host_view) = host_guest_cpu else {
        panic!("expected x86_64 guest_cpu, got {host_guest_cpu:?}");
    };

    // 1. Cold boot populates RunningSandbox::guest_cpu() and live capture records it in the manifest.
    let mut sb = RunningSandbox::launch_native(boot_from_elf(build_job_id_reader_guest_elf()))
        .expect("launch");
    assert_eq!(sb.guest_cpu(), Some(host_guest_cpu));
    assert!(console.capture.wait_for("READY\n", Duration::from_secs(5)));

    let snap1 = sb
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(8, 1), HostArch::X86_64),
        )
        .expect("snapshot_live 1");
    assert_eq!(snap1.manifest.guest_cpu, Some(host_guest_cpu));

    let _ = sb.send_sigkill();
    let comp = sb
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original exits");
    assert_eq!(comp.live_frames_after_teardown, 0);
    drop(sb);

    // 2. Restore from a manifest whose recorded guest_cpu is a strict subset of this host:
    //    the restored sandbox MUST preserve the original recorded guest_cpu both in itself
    //    and in any subsequent snapshot captured from it (rather than recomputing host features).
    let mut subset_raw = host_view;
    subset_raw.leaf7_ebx = 0;
    subset_raw.leaf7_ecx = 0;
    subset_raw.leaf7_edx = 0;
    subset_raw.leaf7_1_eax = 0;
    let subset_cpu = GuestCpuFeatures::X86_64(subset_raw);

    let mut subset_manifest = snap1.manifest.clone();
    subset_manifest.guest_cpu = Some(subset_cpu);
    let (subset_manifest_id, _) = subset_manifest
        .commit(store.as_ref())
        .expect("commit subset manifest");

    console.capture.clear();
    let (mut restored, info) =
        RunningSandbox::restore_native(&store, &subset_manifest_id, RestoreOptions::resume(1))
            .expect("restore from compatible subset guest_cpu");
    assert_eq!(info.manifest.guest_cpu, Some(subset_cpu));
    assert_eq!(restored.guest_cpu(), Some(subset_cpu));

    // Capture a second snapshot from the restored sandbox while it is still sleeping in nanosleep;
    // it must re-record the original boot-time `subset_cpu`, NOT `host_guest_cpu`.
    let snap2 = restored
        .snapshot_live(
            &store,
            CaptureOptions::durable_delta(JobId::new(8, 1), HostArch::X86_64),
        )
        .expect("snapshot_live from restored sandbox");
    assert_eq!(snap2.manifest.guest_cpu, Some(subset_cpu));

    let comp = restored
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("restored guest exits");
    assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)));
    assert_eq!(comp.live_frames_after_teardown, 0);

    // 3. Restore MUST fail cleanly with IncompatibleGuestCpu when the manifest requires a
    //    missing x86-64 feature bit not present on this host.
    let host_raw = rvisor_kernel_platform::host_cpu_features();
    let mut missing_feat = host_view;
    if !host_raw.leaf7_ebx != 0 {
        missing_feat.leaf7_ebx |= 1u32 << (!host_raw.leaf7_ebx).trailing_zeros();
    } else {
        missing_feat.reserved[0] |= 1;
    }
    let mut incompat_manifest = snap1.manifest.clone();
    incompat_manifest.guest_cpu = Some(GuestCpuFeatures::X86_64(missing_feat));
    let (incompat_id, _) = incompat_manifest
        .commit(store.as_ref())
        .expect("commit incompatible x86_64 manifest");
    let err = RunningSandbox::restore_native(&store, &incompat_id, RestoreOptions::resume(1))
        .err()
        .expect("restore with missing x86_64 feature must fail");
    assert!(
        matches!(
            err,
            WardenError::Snapshot(SnapshotError::IncompatibleGuestCpu(_))
        ),
        "expected IncompatibleGuestCpu, got {err:?}"
    );

    // 4. Restore MUST also fail cleanly with IncompatibleGuestCpu on clflush_size mismatch,
    //    and refuse cross-arch arm64 manifests.
    let mut bad_clflush = host_view;
    bad_clflush.clflush_size = if host_raw.clflush_size == 8 { 16 } else { 8 };
    let mut clflush_manifest = snap1.manifest.clone();
    clflush_manifest.guest_cpu = Some(GuestCpuFeatures::X86_64(bad_clflush));
    let (clflush_id, _) = clflush_manifest
        .commit(store.as_ref())
        .expect("commit clflush mismatch manifest");
    let err = RunningSandbox::restore_native(&store, &clflush_id, RestoreOptions::resume(1))
        .err()
        .expect("restore with clflush_size mismatch must fail");
    assert!(
        matches!(
            err,
            WardenError::Snapshot(SnapshotError::IncompatibleGuestCpu(_))
        ),
        "expected IncompatibleGuestCpu for clflush_size mismatch, got {err:?}"
    );

    let mut cross_arch_manifest = snap1.manifest.clone();
    cross_arch_manifest.arch = HostArch::Arm64;
    cross_arch_manifest.guest_cpu = Some(GuestCpuFeatures::Arm64(
        rvisor_kernel_arch::arm64::CpuFeatures {
            hwcap: rvisor_kernel_arch::arm64::hwcap::FP | rvisor_kernel_arch::arm64::hwcap::ASIMD,
            ..rvisor_kernel_arch::arm64::CpuFeatures::default()
        },
    ));
    assert!(matches!(
        rvisor_warden::cpu_snapshot::check_host_can_restore_manifest(&cross_arch_manifest),
        Err(SnapshotError::IncompatibleGuestCpu(_))
    ));
    let (cross_arch_id, _) = cross_arch_manifest
        .commit(store.as_ref())
        .expect("commit cross-arch arm64 manifest");
    let err = RunningSandbox::restore_native(&store, &cross_arch_id, RestoreOptions::resume(1))
        .err()
        .expect("cross-arch arm64 restore on x86_64 must fail");
    assert!(
        matches!(
            err,
            WardenError::Snapshot(
                SnapshotError::IncompatibleGuestCpu(_) | SnapshotError::InvalidManifest(_)
            )
        ),
        "expected cross-arch restore rejection, got {err:?}"
    );
}

const SHM_BASE: u64 = 0x2000_0000;
const SHM_DATA_PAGES: u64 = 15;
const SHM_PHASE: u64 = SHM_BASE + SHM_DATA_PAGES * (PAGE_SIZE as u64);

/// Wait until the phase word in the shared mapping is at least `phase`.
fn emit_wait_phase(a: &mut X86Asm, phase: u64) {
    let (again, done) = (a.new_label(), a.new_label());
    a.bind_label(again);
    a.mov_r64_imm64(7, SHM_PHASE);
    a.emit(&[0x48, 0x8B, 0x07]); // mov rax, [rdi]
    a.mov_r64_imm64(1, phase);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x83, done); // jae
    a.emit_nanosleep_ms(1);
    a.jmp_rel32(again);
    a.bind_label(done);
}

fn emit_verify_shared_anon_pages(a: &mut X86Asm, fail_old: usize, fail_new: usize) {
    a.emit_verify_pages(0, 3, SALT_V0, fail_old);
    a.emit_verify_pages(3, 4, SALT_V2, fail_new);
    a.emit_verify_pages(4, 5, SALT_V0, fail_old);
    a.emit_verify_pages(5, 6, SALT_V1, fail_new);
    a.emit_verify_pages(6, SHM_DATA_PAGES, SALT_V0, fail_old);
}

/// Parent and child share 15 data pages and a phase word, all written by the parent
/// before `fork`. The host advances the phase with SIGUSR1 to the parent, whose handler
/// increments the word. Before phase 1 the child writes page 3. After phase 1 the child
/// rewrites page 3 and the parent writes page 5; after phase 2 both verify every page.
fn build_shared_anon_fork_delta_guest_elf() -> Vec<u8> {
    let mut a = X86Asm::new();
    let [child_lbl, h_usr1, restorer] = [(); 3].map(|()| a.new_label());
    let fails: Vec<usize> = (0..9).map(|_| a.new_label()).collect();

    for (addr, len, flags) in [
        (SIG_ALT, SIG_ALT_SIZE + 0x2000, 0x32u64), // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED
        (SHM_BASE, (SHM_DATA_PAGES + 1) * (PAGE_SIZE as u64), 0x31), // MAP_SHARED | ..
    ] {
        a.mov_r64_imm64(0, 9); // SYS_mmap
        a.mov_r64_imm64(7, addr);
        a.mov_r64_imm64(6, len);
        a.mov_r64_imm64(2, 3); // PROT_READ | PROT_WRITE
        a.mov_r64_imm64(10, flags);
        a.mov_r64_imm64(8, u64::MAX);
        a.mov_r64_imm64(9, 0);
        a.syscall();
        a.mov_r64_imm64(1, addr);
        a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
        a.jcc_rel32(0x85, fails[0]);
    }
    a.mov_r64_imm64(12, SHM_BASE);
    a.emit_fill_pages(0, SHM_DATA_PAGES, SALT_V0);
    emit_store_u64(&mut a, SHM_PHASE, 0);
    emit_sigaction(&mut a, 10, h_usr1, 0, restorer);
    emit_jump_if_rax_nonzero(&mut a, fails[1]);

    // clone(SIGCHLD, 0, 0, 0, 0)
    a.mov_r64_imm64(8, 0);
    emit_syscall4(&mut a, 56, [17, 0, 0, 0]);
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc_rel32(0x88, fails[2]); // js
    a.jcc_rel32(0x84, child_lbl); // jz

    a.emit(&[0x49, 0x89, 0xC5]); // mov r13, rax
    a.emit_write_stdout(b"PARENT_P0\n");
    emit_wait_phase(&mut a, 1);
    a.emit_fill_pages(5, 6, SALT_V1);
    a.emit_write_stdout(b"PARENT_P1\n");
    emit_wait_phase(&mut a, 2);
    a.emit(&[0x48, 0x83, 0xEC, 0x10]); // sub rsp, 16
    a.emit(&[0x31, 0xC0, 0x48, 0x89, 0x04, 0x24]); // xor eax, eax; mov [rsp], rax
    a.emit(&[0x4C, 0x89, 0xEF]); // mov rdi, r13
    a.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
    a.emit(&[0x31, 0xD2]); // xor edx, edx
    a.emit(&[0x45, 0x31, 0xD2]); // xor r10d, r10d
    a.mov_r64_imm64(0, 61); // SYS_wait4
    a.syscall();
    a.emit(&[0x4C, 0x39, 0xE8]); // cmp rax, r13
    a.jcc_rel32(0x85, fails[3]);
    a.emit(&[0x8B, 0x04, 0x24]); // mov eax, [rsp]
    a.emit(&[0x85, 0xC0]); // test eax, eax
    a.jcc_rel32(0x85, fails[4]);
    a.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
    emit_verify_shared_anon_pages(&mut a, fails[5], fails[6]);
    a.emit_write_stdout(b"PARENT_OK\n");
    a.emit_exit_group(0);

    a.bind_label(child_lbl);
    a.emit_fill_pages(3, 4, SALT_V1);
    a.emit_write_stdout(b"CHILD_P0\n");
    emit_wait_phase(&mut a, 1);
    a.emit_fill_pages(3, 4, SALT_V2);
    a.emit_write_stdout(b"CHILD_P1\n");
    emit_wait_phase(&mut a, 2);
    emit_verify_shared_anon_pages(&mut a, fails[7], fails[8]);
    a.emit_write_stdout(b"CHILD_OK\n");
    a.emit_exit_group(0);

    a.bind_label(h_usr1);
    a.mov_r64_imm64(7, SHM_PHASE);
    a.emit(&[0xF0, 0x48, 0xFF, 0x07]); // lock inc qword [rdi]
    a.emit(&[0xC3]); // ret

    a.bind_label(restorer);
    a.mov_r64_imm64(0, 15); // rt_sigreturn
    a.syscall();

    for (i, &label) in fails.iter().enumerate() {
        a.bind_label(label);
        a.emit_exit_group(10 + i as u64);
    }
    a.build_elf64()
}

#[test]
fn live_x86_64_shared_anon_fork_live_delta_across_backends() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-shared-anon-fork");
    let blob_dir = dir.path().join("blobs");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
    {
        backends.push(PlatformBackend::Kvm);
    }

    // Pages 3 and 5 and the phase word change between the snapshots; the rest stay clean.
    const CLEAN_SHARED_PAGES: u64 = SHM_DATA_PAGES - 2;
    let elf = build_shared_anon_fork_delta_guest_elf();
    let wait_markers = |backend: PlatformBackend, markers: [&str; 2]| {
        for marker in markers {
            assert!(
                console.capture.wait_for(marker, Duration::from_secs(10)),
                "{backend:?} missing {marker:?}: {:?}",
                console.capture.text()
            );
        }
    };

    for (b_idx, &backend) in backends.iter().enumerate() {
        console.capture.clear();
        let mut orig = RunningSandbox::launch_on_backend(backend, boot_from_elf(elf.clone()))
            .unwrap_or_else(|e| panic!("launch {backend:?}: {e}"));
        wait_markers(backend, ["PARENT_P0\n", "CHILD_P0\n"]);

        let _snap1 = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(
                    JobId::new(91, b_idx as u64 * 10 + 1),
                    HostArch::X86_64,
                ),
            )
            .unwrap_or_else(|e| panic!("{backend:?} snap1 failed: {e}"));

        // Only now may the guest write: every store below lands on a page the first
        // snapshot write-protected, in a process that had it writable before.
        orig.send_signal(10)
            .unwrap_or_else(|e| panic!("{backend:?} SIGUSR1: {e:?}"));
        wait_markers(backend, ["PARENT_P1\n", "CHILD_P1\n"]);

        let snap2 = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_delta(
                    JobId::new(91, b_idx as u64 * 10 + 2),
                    HostArch::X86_64,
                ),
            )
            .unwrap_or_else(|e| panic!("{backend:?} snap2 failed: {e}"));
        assert!(
            snap2.stats.clean_pages_reused >= CLEAN_SHARED_PAGES,
            "{backend:?} expected at least {CLEAN_SHARED_PAGES} clean pages reused in snap2, got {:?}",
            snap2.stats
        );
        // Private pages alone satisfy the count above; the untouched shared pages are not read.
        assert!(
            snap2.stats.dirty_pages_scanned < CLEAN_SHARED_PAGES,
            "{backend:?} snap2 scanned the untouched shared pages: {:?}",
            snap2.stats
        );

        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("orig exit");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);
        drop(orig);

        console.capture.clear();
        let (mut restored, _) = RunningSandbox::restore_on_backend(
            backend,
            &store,
            &snap2.manifest_id,
            RestoreOptions::resume(1),
        )
        .unwrap_or_else(|e| panic!("{backend:?} restore failed: {e}"));
        restored
            .send_signal(10)
            .unwrap_or_else(|e| panic!("{backend:?} SIGUSR1: {e:?}"));
        let comp = restored
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("restored exit");
        let output = console.capture.text();
        assert_eq!(
            comp.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?} restored guest failed (output={output:?})"
        );
        assert!(
            output.contains("CHILD_OK\n") && output.contains("PARENT_OK\n"),
            "{backend:?} missing CHILD_OK/PARENT_OK in {output:?}"
        );
        assert_eq!(comp.live_frames_after_teardown, 0);
    }
}

fn build_unix_listener_guest_elf(sleep_ms: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let fail_sock = a.new_label();
    let fail_bind = a.new_label();
    let fail_listen = a.new_label();
    let fail_client = a.new_label();
    let fail_connect = a.new_label();
    let fail_accept = a.new_label();
    let fail_io = a.new_label();

    let mut sockaddr = Vec::new();
    sockaddr.extend_from_slice(&1u16.to_le_bytes()); // AF_UNIX
    sockaddr.push(0); // abstract namespace leading NUL
    sockaddr.extend_from_slice(b"rvisor\0live-sock");
    let addr_len = sockaddr.len() as u64;
    let addr_off = a.add_rodata_bytes(&sockaddr);
    let ping_off = a.add_rodata_bytes(b"PING");

    // listener = socket(AF_UNIX=1, SOCK_SEQPACKET=5, 0)
    a.mov_r64_imm64(0, 41);
    a.mov_r64_imm64(7, 1);
    a.mov_r64_imm64(6, 5);
    a.mov_r64_imm64(2, 0);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_sock);
    a.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax

    // bind(listener, &sockaddr, addr_len)
    a.mov_r64_imm64(0, 49);
    a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
    a.lea_rsi_rodata(addr_off);
    a.mov_r64_imm64(2, addr_len);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_bind);

    // listen(listener, 4)
    a.mov_r64_imm64(0, 50);
    a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
    a.mov_r64_imm64(6, 4);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_listen);

    a.emit_write_stdout(b"READY\n");
    a.emit_nanosleep_ms(sleep_ms);

    // After restore: client = socket(AF_UNIX=1, SOCK_SEQPACKET=5, 0)
    a.mov_r64_imm64(0, 41);
    a.mov_r64_imm64(7, 1);
    a.mov_r64_imm64(6, 5);
    a.mov_r64_imm64(2, 0);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_client);
    a.emit(&[0x49, 0x89, 0xC5]); // mov r13, rax

    // connect(client, &sockaddr, addr_len)
    a.mov_r64_imm64(0, 42);
    a.emit(&[0x4C, 0x89, 0xEF]); // mov rdi, r13
    a.lea_rsi_rodata(addr_off);
    a.mov_r64_imm64(2, addr_len);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_connect);

    // accepted = accept4(listener, NULL, NULL, 0)
    a.mov_r64_imm64(0, 288);
    a.emit(&[0x4C, 0x89, 0xE7]); // mov rdi, r12
    a.mov_r64_imm64(6, 0);
    a.mov_r64_imm64(2, 0);
    a.mov_r64_imm64(10, 0);
    a.syscall();
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc_rel32(0x88, fail_accept);
    a.emit(&[0x49, 0x89, 0xC6]); // mov r14, rax

    // write(client, "PING", 4)
    a.mov_r64_imm64(0, 1);
    a.emit(&[0x4C, 0x89, 0xEF]); // mov rdi, r13
    a.lea_rsi_rodata(ping_off);
    a.mov_r64_imm64(2, 4);
    a.syscall();
    a.emit(&[0x48, 0x83, 0xF8, 0x04]); // cmp rax, 4
    a.jcc_rel32(0x85, fail_io);

    // read(accepted, rsp_buf, 4) and verify "PING"
    a.emit(&[0x48, 0x83, 0xEC, 0x10]); // sub rsp, 16
    a.mov_r64_imm64(0, 0);
    a.emit(&[0x4C, 0x89, 0xF7]); // mov rdi, r14
    a.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
    a.mov_r64_imm64(2, 4);
    a.syscall();
    a.emit(&[0x48, 0x83, 0xF8, 0x04]); // cmp rax, 4
    a.jcc_rel32(0x85, fail_io);
    a.emit(&[0x8B, 0x04, 0x24]); // mov eax, [rsp]
    a.mov_r64_imm64(2, u32::from_le_bytes(*b"PING") as u64);
    a.emit(&[0x48, 0x39, 0xD0]); // cmp rax, rdx
    a.jcc_rel32(0x85, fail_io);
    a.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16

    a.emit_write_stdout(b"UNIX_OK\n");
    a.emit_exit_group(0);

    a.bind_label(fail_sock);
    a.emit_exit_group(11);
    a.bind_label(fail_bind);
    a.emit_exit_group(12);
    a.bind_label(fail_listen);
    a.emit_exit_group(13);
    a.bind_label(fail_client);
    a.emit_exit_group(14);
    a.bind_label(fail_connect);
    a.emit_exit_group(15);
    a.bind_label(fail_accept);
    a.emit_exit_group(16);
    a.bind_label(fail_io);
    a.emit_exit_group(17);

    a.build_elf64()
}

#[test]
fn live_snapshot_restore_abstract_unix_listener() {
    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-live-snap-unix-listener");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(dir.path()).expect("open store"));

    let elf = build_unix_listener_guest_elf(400);
    let mut orig = RunningSandbox::launch_native(boot_from_elf(elf)).expect("launch guest");

    if !console.capture.wait_for("READY\n", Duration::from_secs(2)) {
        let comp = orig.recv_completion_timeout(Duration::from_millis(500));
        panic!(
            "guest never emitted READY; console={:?}; comp={comp:?}",
            console.capture.text()
        );
    }

    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(9, 1), HostArch::X86_64),
        )
        .expect("live snapshot with listening abstract Unix socket");

    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original exits");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);
    drop(orig);
    console.capture.clear();

    let (mut restored, _) =
        RunningSandbox::restore_native(&store, &snap.manifest_id, RestoreOptions::resume(1))
            .expect("restore sandbox with listening abstract Unix socket");
    let comp = restored
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("restored guest exits");
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "restored guest failed; console={:?}",
        console.capture.text()
    );
    assert!(
        console.capture.text().contains("UNIX_OK\n"),
        "expected UNIX_OK, got {:?}",
        console.capture.text()
    );
    assert_eq!(comp.live_frames_after_teardown, 0);
}

// ============================================================================
// Test 9: KVM Delta Snapshot Under Signal Load (#1562)
// ============================================================================

/// Wait until the qword at `addr` is at least `phase`.
fn emit_wait_phase_at(a: &mut X86Asm, addr: u64, phase: u64) {
    let (again, done) = (a.new_label(), a.new_label());
    a.bind_label(again);
    a.mov_r64_imm64(7, addr);
    a.emit(&[0x48, 0x8B, 0x07]); // mov rax, [rdi]
    a.mov_r64_imm64(1, phase);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x83, done); // jae
    a.emit_nanosleep_ms(1);
    a.jmp_rel32(again);
    a.bind_label(done);
}

/// Guest that maps `num_pages` private anonymous pages, writes pass-1 (`SALT_V0`),
/// waits for host `SIGUSR1`, overwrites all `num_pages` pages with pass-2 (`SALT_V1`),
/// waits for host `SIGUSR1`, then verifies every 8-byte word matches `SALT_V1`.
/// Installs a no-op `SIGUSR2` handler so the host can drive concurrent vCPU kicks
/// during `snap1` and `snap2`.
fn build_kvm_signal_load_delta_guest_elf(num_pages: u64) -> Vec<u8> {
    let mut a = X86Asm::new();
    let [h_usr1, h_usr2, restorer] = [(); 3].map(|()| a.new_label());
    let fail_ctrl = a.new_label();
    let fail_sig = a.new_label();
    let fail_mmap = a.new_label();
    let fail_mem = a.new_label();

    // Control page at SIG_ALT for phase word (SIG_DATA) and sigaction buffer (SIG_ACT).
    a.mov_r64_imm64(0, 9); // SYS_mmap
    a.mov_r64_imm64(7, SIG_ALT);
    a.mov_r64_imm64(6, SIG_ALT_SIZE + 0x2000);
    a.mov_r64_imm64(2, 3); // PROT_READ | PROT_WRITE
    a.mov_r64_imm64(10, 0x32); // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED
    a.mov_r64_imm64(8, u64::MAX);
    a.mov_r64_imm64(9, 0);
    a.syscall();
    a.mov_r64_imm64(1, SIG_ALT);
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc_rel32(0x85, fail_ctrl);

    emit_store_u64(&mut a, SIG_DATA, 0);
    emit_sigaction(&mut a, 10, h_usr1, 0, restorer);
    emit_jump_if_rax_nonzero(&mut a, fail_sig);
    emit_sigaction(&mut a, 12, h_usr2, 0, restorer);
    emit_jump_if_rax_nonzero(&mut a, fail_sig);

    a.emit_mmap_anon_to_r12(num_pages, fail_mmap);

    // Pass 1: fill all pages with SALT_V0, signal ready, wait for phase 1.
    a.emit_fill_pages(0, num_pages, SALT_V0);
    a.emit_write_stdout(b"P1_READY\n");
    emit_wait_phase_at(&mut a, SIG_DATA, 1);

    // Pass 2: overwrite all pages with SALT_V1, signal ready, wait for phase 2.
    a.emit_fill_pages(0, num_pages, SALT_V1);
    a.emit_write_stdout(b"P2_READY\n");
    emit_wait_phase_at(&mut a, SIG_DATA, 2);

    // Final verification after restore of snap2.
    a.emit_verify_pages(0, num_pages, SALT_V1, fail_mem);
    a.emit_write_stdout(b"PASS2_VERIFIED_OK\n");
    a.emit_exit_group(0);

    a.bind_label(h_usr1);
    a.mov_r64_imm64(7, SIG_DATA);
    a.emit(&[0xF0, 0x48, 0xFF, 0x07]); // lock inc qword [rdi]
    a.emit(&[0xC3]); // ret

    a.bind_label(h_usr2);
    a.emit(&[0xC3]); // ret

    a.bind_label(restorer);
    a.mov_r64_imm64(0, 15); // rt_sigreturn
    a.syscall();

    a.bind_label(fail_ctrl);
    a.emit_exit_group(10);
    a.bind_label(fail_sig);
    a.emit_exit_group(11);
    a.bind_label(fail_mmap);
    a.emit_exit_group(12);
    a.bind_label(fail_mem);
    a.emit_exit_group(20);

    a.build_elf64()
}

#[test]
fn live_x86_64_kvm_delta_snapshot_under_signal_load() {
    use std::sync::atomic::AtomicBool;

    if fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("SKIP live_x86_64_kvm_delta_snapshot_under_signal_load: /dev/kvm unavailable");
        return;
    }

    const NUM_PAGES: u64 = 1024; // 4 MiB private anonymous working set

    let console = ConsoleTestGuard::install();
    let dir = TempDirGuard::new("rvisor-kvm-delta-sigload");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open LocalDirStore"));

    let elf = build_kvm_signal_load_delta_guest_elf(NUM_PAGES);
    let mut orig = RunningSandbox::launch_on_backend(PlatformBackend::Kvm, boot_from_elf(elf))
        .expect("launch KVM guest");

    assert!(
        console
            .capture
            .wait_for("P1_READY\n", Duration::from_secs(5)),
        "KVM guest never reached P1_READY; console={:?}",
        console.capture.text()
    );

    let capture_under_signal_load = |sb: &RunningSandbox, opts: CaptureOptions| {
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = AtomicBool::new(false);
        let snapshotter = sb.live_snapshotter();
        let store_ref = &store;
        std::thread::scope(|s| {
            let stop_ref = &stop;
            let snap_handle = s.spawn(move || {
                let _stop_guard = StopOnDrop(stop_ref);
                snapshotter.snapshot_live(store_ref, opts)
            });
            let pid = rustix::process::getpid();
            while !stop.load(Ordering::Relaxed) {
                // Drive real KVM vCPU SIGUSR1 kicks via guest SIGUSR2 plus host SIGUSR1 load.
                let _ = sb.send_signal(12);
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::USR1);
                std::thread::sleep(Duration::from_micros(100));
            }
            snap_handle.join().expect("snapshot thread panicked")
        })
    };

    // Pass 1 full snapshot under concurrent signal load (exercises KVM_RESET_DIRTY_RINGS).
    let snap1 = capture_under_signal_load(
        &orig,
        CaptureOptions::durable_full(JobId::new(1562, 1), HostArch::X86_64),
    )
    .expect("KVM snap1 under signal load");
    assert_eq!(snap1.manifest.mode, SnapshotMode::Full);
    assert!(
        snap1.stats.dirty_pages_committed >= NUM_PAGES,
        "expected >= {NUM_PAGES} pages committed in snap1, got {:?}",
        snap1.stats
    );

    // Advance guest to Pass 2: overwrite all 1024 pages with SALT_V1.
    orig.send_signal(10).expect("SIGUSR1 to advance to pass 2");
    assert!(
        console
            .capture
            .wait_for("P2_READY\n", Duration::from_secs(5)),
        "KVM guest never reached P2_READY; console={:?}",
        console.capture.text()
    );

    // Pass 2 delta snapshot under concurrent signal load.
    let snap2 = capture_under_signal_load(
        &orig,
        CaptureOptions::durable_delta(JobId::new(1562, 2), HostArch::X86_64),
    )
    .expect("KVM snap2 delta under signal load");
    assert_eq!(snap2.manifest.mode, SnapshotMode::Delta);
    assert!(
        snap2.stats.dirty_pages_scanned >= NUM_PAGES,
        "expected >= {NUM_PAGES} dirty pages scanned in snap2 (all pass-2 overwrites tracked), got {:?}",
        snap2.stats
    );
    assert!(
        snap2.stats.dirty_pages_committed >= NUM_PAGES,
        "expected >= {NUM_PAGES} dirty pages committed in snap2, got {:?}",
        snap2.stats
    );

    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("original KVM guest exits");
    assert_eq!(
        orig_comp.live_frames_after_teardown, 0,
        "original KVM sandbox leaked frames"
    );
    drop(orig);
    console.capture.clear();

    // Restore snap2 on KVM and verify every single pass-2 page matches SALT_V1.
    let (mut restored, _) = RunningSandbox::restore_on_backend(
        PlatformBackend::Kvm,
        &store,
        &snap2.manifest_id,
        RestoreOptions::resume(1),
    )
    .expect("restore KVM snap2");
    restored
        .send_signal(10)
        .expect("SIGUSR1 to trigger pass-2 verification");
    let comp = restored
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("restored KVM guest finishes");
    let out = console.capture.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "restored KVM guest pass-2 verification failed (exit 20 = page mismatch); console={out:?}"
    );
    assert!(
        out.contains("PASS2_VERIFIED_OK\n"),
        "expected PASS2_VERIFIED_OK, got {out:?}"
    );
    assert_eq!(
        comp.live_frames_after_teardown, 0,
        "restored KVM sandbox leaked frames"
    );
}
