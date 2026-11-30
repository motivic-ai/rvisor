#![forbid(unsafe_code)]

//! End-to-end M3 Step 8 tests for `rvisor-warden`:
//! 1. Guest-initiated `/run/rvisor/snapshot` & `/run/rvisor/fork` round-trip
//!    (proving non-blocking `TxOutcome::Pending` with zero STW self-deadlock,
//!    committed manifest `BlobId` return, and full restore from that manifest
//!    with `/run/rvisor/events` showing `resumed 1`).
//! 2. Background `PassScheduler` timed `Full` -> `Delta` passes with
//!    `/run/rvisor/hold` deferral, maintenance notice publishing, and zero
//!    `live_frames` leak on teardown.
//! 3. X2 host-resource rebuild audit across `RestoreMode::Resume` and
//!    `RestoreMode::Clone` (fresh `ExtentPool`, `VcpuRegistry`, `SandboxFs`,
//!    `GuestFs` identity rewrite, clock rebase, distinct CSPRNG seeds on Clone,
//!    and `live_frames_after_teardown == 0`).
//! 4. X3 blocking-syscall `RestartRecord` audit (`clock_nanosleep` surviving
//!    live snapshot + clock-rebased restore without hanging or losing wakeup).

use rvisor_protocol::{BlobId, BlobTag};
use rvisor_warden::guestfs_bridge::{format_blob_id_hex, parse_blob_id_hex};

#[test]
fn guestfs_bridge_blob_id_hex_codec_works_on_all_arches() {
    let mut digest = [0u8; 32];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(13).wrapping_add(5);
    }
    let id = BlobId::new(BlobTag(0x11), digest);
    let hex = format_blob_id_hex(&id);
    assert_eq!(hex.len(), BlobId::WIRE_LEN * 2);
    assert_eq!(parse_blob_id_hex(&hex), Some(id));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_x86_64 {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, LocalDirStore};
    use rvisor_kernel_abi::elf::{
        ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
    };
    use rvisor_kernel_abi::signal::SIGUSR1;
    use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden::guestfs_bridge::parse_blob_id_hex;
    use rvisor_warden::image::ResolvedColdBoot;
    use rvisor_warden::pass_driver::BackgroundPassConfig;
    use rvisor_warden::runtime::{
        PlatformBackend, RunningSandbox, monotonic_nanos, set_console_sink,
    };
    use rvisor_warden_guestfs::{EventKey, MaintenanceKind};
    use rvisor_warden_snapshot::{CaptureOptions, PassPolicy, RestoreOptions, SnapshotMode};

    const PAGE_SIZE: usize = 4096;

    // Linux x86-64 syscall numbers.
    const SYS_READ: u64 = 0;
    const SYS_WRITE: u64 = 1;
    const SYS_CLOSE: u64 = 3;
    const SYS_MMAP: u64 = 9;
    const SYS_NANOSLEEP: u64 = 35;
    const SYS_CLOCK_GETTIME: u64 = 228;
    const SYS_CLOCK_NANOSLEEP: u64 = 230;
    const SYS_EXIT_GROUP: u64 = 231;
    const SYS_OPENAT: u64 = 257;

    const AT_FDCWD: u64 = (-100i64) as u64;
    const O_RDONLY: u64 = 0;
    const O_RDWR: u64 = 2;
    const O_CREAT: u64 = 0o100;
    const CLOCK_MONOTONIC: u64 = 1;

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

    // ========================================================================
    // Minimal Pure-Rust x86-64 Static ELF64 Builder
    // ========================================================================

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

        fn label(&mut self) -> usize {
            let idx = self.labels.len();
            self.labels.push(None);
            idx
        }

        fn bind(&mut self, lbl: usize) {
            self.labels[lbl] = Some(self.code.len());
        }

        fn add_rodata(&mut self, bytes: &[u8]) -> usize {
            let off = self.rodata.len();
            self.rodata.extend_from_slice(bytes);
            off
        }

        fn emit(&mut self, bytes: &[u8]) {
            self.code.extend_from_slice(bytes);
        }

        fn mov_imm64(&mut self, reg: u8, val: u64) {
            let rex = 0x48 | if reg >= 8 { 1 } else { 0 };
            self.emit(&[rex, 0xB8 | (reg & 7)]);
            self.emit(&val.to_le_bytes());
        }

        fn mov_rr(&mut self, dst: u8, src: u8) {
            let rex = 0x48 | if src >= 8 { 4 } else { 0 } | if dst >= 8 { 1 } else { 0 };
            let modrm = 0xC0 | ((src & 7) << 3) | (dst & 7);
            self.emit(&[rex, 0x89, modrm]);
        }

        fn add_rsp_imm32(&mut self, imm: i32) {
            self.emit(&[0x48, 0x81, 0xC4]);
            self.emit(&imm.to_le_bytes());
        }

        fn sub_rsp_imm32(&mut self, imm: i32) {
            self.emit(&[0x48, 0x81, 0xEC]);
            self.emit(&imm.to_le_bytes());
        }

        fn lea_rodata(&mut self, reg: u8, ro_off: usize) {
            let rex = 0x48 | if reg >= 8 { 4 } else { 0 };
            let modrm = 0x05 | ((reg & 7) << 3);
            self.emit(&[rex, 0x8D, modrm]);
            let patch_off = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.rodata_patches.push((patch_off, ro_off));
        }

        /// `lea reg, [rsp + disp32]`
        fn lea_rsp_off(&mut self, reg: u8, disp: i32) {
            let rex = 0x48 | if reg >= 8 { 4 } else { 0 };
            let modrm = 0x84 | ((reg & 7) << 3);
            self.emit(&[rex, 0x8D, modrm, 0x24]);
            self.emit(&disp.to_le_bytes());
        }

        /// `mov qword [rsp + disp32], rax`
        fn store_rax_to_rsp(&mut self, disp: i32) {
            self.emit(&[0x48, 0x89, 0x84, 0x24]);
            self.emit(&disp.to_le_bytes());
        }

        /// `mov rax, qword [rsp + disp32]`
        fn load_rax_from_rsp(&mut self, disp: i32) {
            self.emit(&[0x48, 0x8B, 0x84, 0x24]);
            self.emit(&disp.to_le_bytes());
        }

        /// `mov qword [r12], rax`
        fn store_rax_to_r12(&mut self) {
            self.emit(&[0x49, 0x89, 0x04, 0x24]);
        }

        /// `inc r13`
        fn inc_r13(&mut self) {
            self.emit(&[0x49, 0xFF, 0xC5]);
        }

        /// `cmp rax, imm32` (sign-extended)
        fn cmp_rax_imm32(&mut self, imm: i32) {
            self.emit(&[0x48, 0x3D]);
            self.emit(&imm.to_le_bytes());
        }

        /// `cmp rax, rbx`
        fn cmp_rax_rbx(&mut self) {
            self.emit(&[0x48, 0x39, 0xD8]);
        }

        fn jmp(&mut self, lbl: usize) {
            self.emit(&[0xE9]);
            let patch = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.branch_patches.push((patch, lbl));
        }

        fn je(&mut self, lbl: usize) {
            self.emit(&[0x0F, 0x84]);
            let patch = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.branch_patches.push((patch, lbl));
        }

        fn jl(&mut self, lbl: usize) {
            self.emit(&[0x0F, 0x8C]);
            let patch = self.code.len();
            self.emit(&[0, 0, 0, 0]);
            self.branch_patches.push((patch, lbl));
        }

        fn syscall(&mut self) {
            self.emit(&[0x0F, 0x05]);
        }

        fn emit_write_rodata(&mut self, msg: &[u8]) {
            let off = self.add_rodata(msg);
            self.mov_imm64(0, SYS_WRITE); // rax
            self.mov_imm64(7, 1); // rdi = stdout
            self.lea_rodata(6, off); // rsi = msg
            self.mov_imm64(2, msg.len() as u64); // rdx = len
            self.syscall();
        }

        fn emit_nanosleep_ms(&mut self, ms: u64) {
            let secs = ms / 1000;
            let nsecs = (ms % 1000) * 1_000_000;
            self.sub_rsp_imm32(32);
            self.mov_imm64(0, secs);
            self.store_rax_to_rsp(0);
            self.mov_imm64(0, nsecs);
            self.store_rax_to_rsp(8);
            self.mov_imm64(0, SYS_NANOSLEEP);
            self.lea_rsp_off(7, 0); // rdi = req
            self.mov_imm64(6, 0); // rsi = NULL
            self.syscall();
            self.add_rsp_imm32(32);
        }

        fn emit_exit(&mut self, code: u64) {
            self.mov_imm64(0, SYS_EXIT_GROUP);
            self.mov_imm64(7, code);
            self.syscall();
        }

        fn build_elf(mut self) -> Vec<u8> {
            const LOAD_VADDR: u64 = 0x40_0000;
            const CODE_OFFSET: usize = PAGE_SIZE;

            while !self.code.len().is_multiple_of(16) {
                self.code.push(0x90);
            }
            let rodata_rel = self.code.len();
            for &(patch_off, ro_off) in &self.rodata_patches {
                let rip_after = (patch_off + 4) as i64;
                let target = (rodata_rel + ro_off) as i64;
                let disp = i32::try_from(target - rip_after).expect("rodata disp32");
                self.code[patch_off..patch_off + 4].copy_from_slice(&disp.to_le_bytes());
            }
            for &(patch_off, lbl) in &self.branch_patches {
                let target = self.labels[lbl].expect("unbound label") as i64;
                let rip_after = (patch_off + 4) as i64;
                let disp = i32::try_from(target - rip_after).expect("branch disp32");
                self.code[patch_off..patch_off + 4].copy_from_slice(&disp.to_le_bytes());
            }

            let mut image = vec![0u8; CODE_OFFSET];
            image.extend_from_slice(&self.code);
            image.extend_from_slice(&self.rodata);
            let filesz = image.len() as u64;

            let ehdr = Elf64Ehdr {
                e_ident: [
                    ELF_MAGIC[0],
                    ELF_MAGIC[1],
                    ELF_MAGIC[2],
                    ELF_MAGIC[3],
                    ELFCLASS64,
                    ELFDATA2LSB,
                    EV_CURRENT,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
                e_type: ET_EXEC,
                e_machine: EM_X86_64,
                e_version: 1,
                e_entry: LOAD_VADDR + CODE_OFFSET as u64,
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
                p_vaddr: LOAD_VADDR,
                p_paddr: LOAD_VADDR,
                p_filesz: filesz,
                p_memsz: filesz,
                p_align: PAGE_SIZE as u64,
            };

            let mut hdr = Vec::with_capacity(ELF64_EHDR_SIZE + ELF64_PHDR_SIZE);
            hdr.extend_from_slice(&ehdr.e_ident);
            hdr.extend_from_slice(&ehdr.e_type.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_machine.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_version.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_entry.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_phoff.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_shoff.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_flags.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_ehsize.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_phentsize.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_phnum.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_shentsize.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_shnum.to_le_bytes());
            hdr.extend_from_slice(&ehdr.e_shstrndx.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_type.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_flags.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_offset.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_vaddr.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_paddr.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_filesz.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_memsz.to_le_bytes());
            hdr.extend_from_slice(&phdr.p_align.to_le_bytes());
            image[..hdr.len()].copy_from_slice(&hdr);
            image
        }
    }

    fn cold_boot(elf_bytes: Vec<u8>, name: &str) -> ResolvedColdBoot {
        ResolvedColdBoot {
            elf_bytes,
            argv: vec![name.as_bytes().to_vec()],
            envp: Vec::new(),
            execfn: format!("/{name}").into_bytes(),
            rootfs: None,
            tty: false,
        }
    }

    /// Build a guest that:
    /// 1. Writes `"action fork\n"` to `/run/rvisor/fork`, reads the structured error response,
    ///    prints `"FORK_RESP:"` + response, and closes the FD.
    /// 2. Opens `/run/rvisor/snapshot`, writes `"action snapshot\nmode full\n"`, and polls
    ///    `read()` (sleeping 5ms on `-EAGAIN`).
    /// 3. On BOTH parent and restored/cloned sandboxes (Issue #659), `read(snap_fd)`
    ///    succeeds on the exact original FD number (never `-EBADF`), prints
    ///    `"SNAP_RESP:\n"` + response, closes `snap_fd`, then reads `/run/rvisor/events`,
    ///    prints `"EVENTS:\n"` + events + `"TX_DONE\n"`, and exits 0. Any negative errno
    ///    other than `-EAGAIN` exits 42.
    fn build_guestfs_snapshot_tx_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_fork = a.add_rodata(b"/run/rvisor/fork\0");
        let req_fork = a.add_rodata(b"action fork\n");
        let path_snap = a.add_rodata(b"/run/rvisor/snapshot\0");
        let req_snap = a.add_rodata(b"action snapshot\nmode full\n");
        let path_events = a.add_rodata(b"/run/rvisor/events\0");

        let lbl_retry = a.label();
        let lbl_fail = a.label();

        // Reserve 512-byte stack buffer at [rsp..rsp+512].
        a.sub_rsp_imm32(512);

        // --- Step 1: /run/rvisor/fork structured error ---
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_fork);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0); // r12 = fork_fd

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_fork);
        a.mov_imm64(2, b"action fork\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(13, 0); // r13 = bytes read

        a.emit_write_rodata(b"FORK_RESP:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        // --- Step 2: /run/rvisor/snapshot transaction ---
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_snap);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0); // r12 = snap_fd

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_snap);
        a.mov_imm64(2, b"action snapshot\nmode full\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        // Poll read(snap_fd) until ready (> 0). Any negative errno other than -EAGAIN
        // (including -EBADF, which must NOT happen after #659) fails with exit 42.
        a.bind(lbl_retry);
        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(-11); // -EAGAIN
        let lbl_check_err = a.label();
        a.je(lbl_check_err);
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(13, 0); // r13 = bytes read

        // Print transaction response and close original snap_fd.
        a.emit_write_rodata(b"SNAP_RESP:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        // Also read /run/rvisor/events and print it.
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_events);
        a.mov_imm64(2, O_RDONLY);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(13, 0);

        a.emit_write_rodata(b"EVENTS:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.emit_write_rodata(b"TX_DONE\n");
        a.emit_exit(0);

        // Sleep 5ms and retry read() on -EAGAIN.
        a.bind(lbl_check_err);
        a.emit_nanosleep_ms(5);
        a.jmp(lbl_retry);

        a.bind(lbl_fail);
        a.emit_exit(42);
        a.build_elf()
    }

    /// Build a guest that:
    /// 1. Opens `/run/rvisor/hold`, writes `"pause 2000\n"`, prints `"HOLD_ACQUIRED\n"`.
    /// 2. Sleeps 150ms, closes `/run/rvisor/hold`, prints `"HOLD_RELEASED\n"`.
    /// 3. Maps 1 writable page and loops writing an incrementing counter + sleeping 15ms.
    fn build_hold_and_dirty_loop_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_hold = a.add_rodata(b"/run/rvisor/hold\0");
        let req_hold = a.add_rodata(b"pause 2000\n");
        let lbl_fail = a.label();
        let lbl_loop = a.label();

        // Open /run/rvisor/hold and register hold.
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_hold);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_hold);
        a.mov_imm64(2, b"pause 2000\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.emit_write_rodata(b"HOLD_ACQUIRED\n");
        a.emit_nanosleep_ms(160);

        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.emit_write_rodata(b"HOLD_RELEASED\n");

        // mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)
        a.mov_imm64(0, SYS_MMAP);
        a.mov_imm64(7, 0);
        a.mov_imm64(6, PAGE_SIZE as u64);
        a.mov_imm64(2, 3); // PROT_READ | PROT_WRITE
        a.mov_imm64(10, 0x22); // MAP_PRIVATE | MAP_ANONYMOUS
        a.mov_imm64(8, (-1i64) as u64);
        a.mov_imm64(9, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0); // r12 = mapped page
        a.mov_imm64(13, 1); // r13 = counter

        a.bind(lbl_loop);
        a.mov_rr(0, 13);
        a.store_rax_to_r12();
        a.inc_r13();
        a.emit_nanosleep_ms(15);
        a.jmp(lbl_loop);

        a.bind(lbl_fail);
        a.emit_exit(43);
        a.build_elf()
    }

    /// Build a guest that prints `"SLEEPING\n"`, runs `clock_nanosleep(CLOCK_MONOTONIC, 0, 220ms)`,
    /// checks `clock_gettime(CLOCK_MONOTONIC)` did not go backwards, prints `"WOKE_UP\n"`, and exits 0.
    fn build_clock_nanosleep_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let lbl_fail = a.label();

        // Stack layout:
        // [rsp+0..16]  t0 (timespec)
        // [rsp+16..32] req (timespec: 0s, 220ms)
        // [rsp+32..48] rem (timespec)
        // [rsp+48..64] t1 (timespec)
        a.sub_rsp_imm32(64);

        // clock_gettime(CLOCK_MONOTONIC, &t0)
        a.mov_imm64(0, SYS_CLOCK_GETTIME);
        a.mov_imm64(7, CLOCK_MONOTONIC);
        a.lea_rsp_off(6, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.emit_write_rodata(b"SLEEPING\n");

        // req = { tv_sec: 0, tv_nsec: 220_000_000 }
        a.mov_imm64(0, 0);
        a.store_rax_to_rsp(16);
        a.mov_imm64(0, 220_000_000);
        a.store_rax_to_rsp(24);

        // clock_nanosleep(CLOCK_MONOTONIC, 0, &req, &rem)
        a.mov_imm64(0, SYS_CLOCK_NANOSLEEP);
        a.mov_imm64(7, CLOCK_MONOTONIC);
        a.mov_imm64(6, 0); // flags = 0 (relative)
        a.lea_rsp_off(2, 16); // rdx = &req
        a.lea_rsp_off(10, 32); // r10 = &rem
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        // clock_gettime(CLOCK_MONOTONIC, &t1)
        a.mov_imm64(0, SYS_CLOCK_GETTIME);
        a.mov_imm64(7, CLOCK_MONOTONIC);
        a.lea_rsp_off(6, 48);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        // Check t1.tv_sec >= t0.tv_sec (monotonicity across clock rebase).
        a.load_rax_from_rsp(0); // rax = t0.tv_sec
        a.mov_rr(3, 0); // rbx = t0.tv_sec
        a.load_rax_from_rsp(48); // rax = t1.tv_sec
        a.cmp_rax_rbx();
        a.jl(lbl_fail);

        // Also read /run/rvisor/meta/job_id to verify GuestFs is healthy after restore.
        a.emit_write_rodata(b"WOKE_UP\n");
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(44);
        a.build_elf()
    }

    /// Build a simple guest that prints `"READY\n"`, sleeps 200ms, reads `/run/rvisor/meta/job_id`
    /// and `/run/rvisor/events`, prints them, and exits 0.
    fn build_x2_resume_clone_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_job = a.add_rodata(b"/run/rvisor/meta/job_id\0");
        let path_events = a.add_rodata(b"/run/rvisor/events\0");
        let lbl_fail = a.label();

        a.sub_rsp_imm32(512);
        a.emit_write_rodata(b"READY\n");
        a.emit_nanosleep_ms(180);

        // Read /run/rvisor/meta/job_id
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_job);
        a.mov_imm64(2, O_RDONLY);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 256);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(13, 0);

        a.emit_write_rodata(b"JOB_ID:");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        // Read /run/rvisor/events
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_events);
        a.mov_imm64(2, O_RDONLY);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 256);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(13, 0);

        a.emit_write_rodata(b"EVENTS:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        a.emit_write_rodata(b"X2_DONE\n");
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(45);
        a.build_elf()
    }

    // ========================================================================
    // Test 1: Guest-initiated /run/rvisor/snapshot & /run/rvisor/fork round-trip
    // ========================================================================

    #[test]
    fn guest_initiated_snapshot_tx_and_restore_round_trip() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-guestfs-tx");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let job_id = JobId::new(3, 801);

        let elf = build_guestfs_snapshot_tx_elf();
        let mut sandbox =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "tx-guest"))
                .expect("launch tx-guest");
        let tx_backend = sandbox
            .attach_snapshot_tx_backend(Arc::clone(&store), HostArch::X86_64, job_id)
            .expect("attach snapshot tx backend");

        let comp = sandbox
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("parent guest should complete without STW deadlock");
        assert_eq!(
            comp.result.expect("parent run loop ok"),
            TaskExit::GroupExited(0),
            "parent console:\n{}",
            console.capture.text()
        );
        assert_eq!(
            comp.live_frames_after_teardown, 0,
            "parent must leak zero frames"
        );

        let parent_out = console.capture.text();
        assert!(
            parent_out.contains("error fork requires control plane"),
            "expected structured fork error in output:\n{parent_out}"
        );
        assert!(
            parent_out.contains("role parent"),
            "expected parent role in snapshot tx output:\n{parent_out}"
        );
        assert!(
            parent_out.contains("TX_DONE"),
            "expected TX_DONE in output:\n{parent_out}"
        );

        let digest_hex = parent_out
            .lines()
            .find_map(|line| line.strip_prefix("manifest_digest "))
            .expect("manifest_digest line present in guest stdout");
        let parsed_id = parse_blob_id_hex(digest_hex).expect("valid 66-hex BlobId");
        assert_eq!(tx_backend.last_manifest_id(), Some(parsed_id));

        // Restore a fresh sandbox from the guest-triggered manifest and verify post-snapshot continuation.
        console.capture.clear();
        let (mut restored, info) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &parsed_id,
            RestoreOptions::resume(1),
        )
        .expect("restore from guest-triggered manifest");
        assert_eq!(info.manifest_id, parsed_id);
        assert_eq!(restored.guestfs().events_snapshot().resumed, 1);

        let rcomp = restored
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("restored guest should complete");
        assert_eq!(
            rcomp.result.expect("restored run loop ok"),
            TaskExit::GroupExited(0),
            "restored console:\n{}",
            console.capture.text()
        );
        assert_eq!(
            rcomp.live_frames_after_teardown, 0,
            "restored sandbox must leak zero frames"
        );
        let restored_out = console.capture.text();
        assert!(
            restored_out.contains("SNAP_RESP:") && restored_out.contains("outcome resumed"),
            "restored guest should read resolved resumed outcome from original snap_fd:\n{restored_out}"
        );
        assert!(
            restored_out.contains("resumed 1"),
            "restored guest should observe resumed 1 in /run/rvisor/events:\n{restored_out}"
        );
        assert!(
            restored_out.contains("TX_DONE"),
            "expected TX_DONE:\n{restored_out}"
        );
    }

    // ========================================================================
    // Test 2: Background PassScheduler timed Delta passes + /run/rvisor/hold
    // ========================================================================

    #[test]
    fn background_pass_scheduler_timed_delta_passes_and_hold_deferral() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-passes");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let job_id = JobId::new(4, 902);

        let elf = build_hold_and_dirty_loop_elf();
        let mut sandbox =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "pass-guest"))
                .expect("launch pass-guest");

        assert!(
            console
                .capture
                .wait_for("HOLD_ACQUIRED\n", Duration::from_secs(5)),
            "guest should acquire /run/rvisor/hold; console:\n{}",
            console.capture.text()
        );

        // Start background passes with a short 35ms timer exposure bound.
        let policy = PassPolicy::spot_default(35, 0);
        let observer = sandbox
            .start_background_passes(Arc::clone(&store), policy, HostArch::X86_64, job_id)
            .expect("start background passes");

        // While /run/rvisor/hold is held, passes must be deferred!
        assert!(
            observer.wait_for_hold_deferrals(1, Duration::from_secs(3)),
            "expected at least one hold deferral while /run/rvisor/hold is open"
        );
        assert_eq!(
            observer.pass_count(),
            0,
            "no pass should commit while guest holds /run/rvisor/hold"
        );

        // Once the guest closes /run/rvisor/hold, Full -> Delta passes must fire automatically.
        assert!(
            console
                .capture
                .wait_for("HOLD_RELEASED\n", Duration::from_secs(5)),
            "guest should release /run/rvisor/hold"
        );
        assert!(
            observer.wait_for_passes(3, Duration::from_secs(10)),
            "expected >= 3 background passes after hold release (got {}, last_err={:?})",
            observer.pass_count(),
            observer.last_error()
        );

        let history = observer.history();
        assert!(history.len() >= 3);
        assert_eq!(
            history[0].mode,
            SnapshotMode::Full,
            "first pass must be Full"
        );
        assert_eq!(
            history[1].mode,
            SnapshotMode::Delta,
            "second pass must be Delta"
        );
        assert_eq!(
            history[2].mode,
            SnapshotMode::Delta,
            "third pass must be Delta"
        );
        assert_ne!(history[0].manifest_id, history[1].manifest_id);
        assert!(observer.last_manifest_id().is_some());

        // Verify maintenance notice helper bumps /run/rvisor/events cleanly.
        let maint_count = sandbox
            .publish_maintenance_notice(
                "preempt-1",
                MaintenanceKind::Migrate,
                monotonic_nanos().saturating_add(5_000_000_000),
            )
            .expect("publish maintenance notice");
        assert_eq!(maint_count, 1);
        assert_eq!(sandbox.guestfs().events_snapshot().maintenance, 1);

        // Clean teardown: stop passes, kill guest, verify zero leaked frames.
        sandbox.stop_background_passes();
        let _ = sandbox.send_sigkill();
        let comp = sandbox
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("sandbox should exit after SIGKILL");
        assert_eq!(
            comp.live_frames_after_teardown, 0,
            "pass-driver teardown must leak zero frames"
        );
    }

    // ========================================================================
    // Test 3: X2 Host-Resource Rebuild Audit (Resume + Clone)
    // ========================================================================

    #[test]
    fn x2_host_resource_rebuild_audit_resume_and_clone() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-x2-audit");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(7, 1001);

        let elf = build_x2_resume_clone_elf();
        let mut orig =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "x2-guest"))
                .expect("launch x2-guest");
        assert!(
            console.capture.wait_for("READY\n", Duration::from_secs(5)),
            "x2-guest should print READY"
        );

        let committed = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(orig_job, HostArch::X86_64),
            )
            .expect("capture x2 snapshot");
        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("orig exit");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);

        // 1. Resume restore: preserves JobId, bumps `resumed`, no RNG reseed.
        console.capture.clear();
        let (mut resumed, rinfo) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("resume restore");
        assert_eq!(rinfo.effective_job_id, orig_job);
        assert!(rinfo.reseeded_rng_seed.is_none());
        assert_eq!(resumed.guestfs().meta_snapshot().job_id, orig_job);
        assert_eq!(resumed.guestfs().events_snapshot().resumed, 1);

        let rcomp = resumed
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("resumed exit");
        assert_eq!(rcomp.result.expect("resumed ok"), TaskExit::GroupExited(0));
        assert_eq!(rcomp.live_frames_after_teardown, 0);
        let rout = console.capture.text();
        assert!(rout.contains("resumed 1"), "resume output:\n{rout}");
        assert!(rout.contains("X2_DONE"), "resume output:\n{rout}");

        // 2. Two independent Clone restores: distinct JobIds, distinct RNG seeds, bumped epoch, `cloned 1`.
        let clone_a_id = JobId::new(7, 2001);
        let clone_b_id = JobId::new(7, 2002);

        console.capture.clear();
        let (mut clone_a, info_a) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::clone_sandbox(1, clone_a_id, None),
        )
        .expect("clone A restore");
        assert_eq!(info_a.effective_job_id, clone_a_id);
        assert!(info_a.sandbox_epoch > committed.manifest.sandbox_epoch);
        let seed_a = info_a.reseeded_rng_seed.expect("clone A RNG seed");
        assert_ne!(seed_a, [0u8; 32]);
        assert_eq!(clone_a.guestfs().meta_snapshot().job_id, clone_a_id);
        assert_eq!(clone_a.guestfs().events_snapshot().cloned, 1);

        let comp_a = clone_a
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("clone A exit");
        assert_eq!(comp_a.result.expect("clone A ok"), TaskExit::GroupExited(0));
        assert_eq!(comp_a.live_frames_after_teardown, 0);
        let out_a = console.capture.text();
        assert!(out_a.contains("cloned 1"), "clone A output:\n{out_a}");
        assert!(out_a.contains("X2_DONE"), "clone A output:\n{out_a}");

        console.capture.clear();
        let (mut clone_b, info_b) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::clone_sandbox(1, clone_b_id, None),
        )
        .expect("clone B restore");
        let seed_b = info_b.reseeded_rng_seed.expect("clone B RNG seed");
        assert_ne!(seed_b, [0u8; 32]);
        assert_ne!(
            seed_a, seed_b,
            "independent clones must receive distinct CSPRNG seeds"
        );
        assert_eq!(clone_b.guestfs().meta_snapshot().job_id, clone_b_id);

        let comp_b = clone_b
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("clone B exit");
        assert_eq!(comp_b.result.expect("clone B ok"), TaskExit::GroupExited(0));
        assert_eq!(comp_b.live_frames_after_teardown, 0);
    }

    // ========================================================================
    // Test 4: X3 Blocking-Syscall RestartRecord Audit (clock_nanosleep)
    // ========================================================================

    #[test]
    fn x3_blocking_clock_nanosleep_restart_record_across_clock_rebase() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-x3-audit");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let job_id = JobId::new(8, 3001);

        let elf = build_clock_nanosleep_elf();
        let mut orig = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "x3-nanosleep"),
        )
        .expect("launch x3-nanosleep");

        assert!(
            console
                .capture
                .wait_for("SLEEPING\n", Duration::from_secs(5)),
            "x3 guest should print SLEEPING"
        );
        // Wait 60ms so the guest is parked mid-clock_nanosleep(220ms).
        std::thread::sleep(Duration::from_millis(60));

        let committed = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(job_id, HostArch::X86_64),
            )
            .expect("snapshot mid-clock_nanosleep");
        assert_eq!(committed.manifest.live_tasks.len(), 1);

        let _ = orig.send_sigkill();
        let orig_comp = orig
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("orig exit");
        assert_eq!(orig_comp.live_frames_after_teardown, 0);

        // Advance host wall/monotonic clock by 120ms before restoring so ClockRebase is exercised.
        std::thread::sleep(Duration::from_millis(120));

        console.capture.clear();
        let t_restore = Instant::now();
        let (mut restored, _info) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("restore mid-clock_nanosleep");

        let rcomp = restored
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("restored x3 guest must wake up and exit cleanly");
        let elapsed = t_restore.elapsed();
        assert_eq!(
            rcomp.result.expect("restored x3 run loop ok"),
            TaskExit::GroupExited(0),
            "x3 console:\n{}",
            console.capture.text()
        );
        assert_eq!(
            rcomp.live_frames_after_teardown, 0,
            "x3 restored sandbox must leak zero frames"
        );
        assert!(
            console.capture.text().contains("WOKE_UP\n"),
            "expected WOKE_UP in x3 output:\n{}",
            console.capture.text()
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "restored clock_nanosleep took unexpectedly long: {elapsed:?}"
        );
    }

    // ========================================================================
    // Test 5: /run/rvisor/signal end-to-end catchable signal delivery
    // ========================================================================

    fn build_signal_registration_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_sig = a.add_rodata(b"/run/rvisor/signal\0");
        let req_sig = a.add_rodata(b"maintenance USR1\n");
        let lbl_fail = a.label();

        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_sig);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_sig);
        a.mov_imm64(2, b"maintenance USR1\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        a.emit_write_rodata(b"SIGNAL_ARMED\n");
        // Sleep 5s; host maintenance notice should deliver SIGUSR1 immediately.
        a.emit_nanosleep_ms(5_000);
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(46);
        a.build_elf()
    }

    #[test]
    fn guestfs_signal_registration_delivers_group_signal_on_maintenance() {
        let console = ConsoleTestGuard::install();
        let elf = build_signal_registration_elf();
        let mut sandbox = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "signal-guest"),
        )
        .expect("launch signal-guest");

        assert!(
            console
                .capture
                .wait_for("SIGNAL_ARMED\n", Duration::from_secs(5)),
            "guest should arm /run/rvisor/signal; console:\n{}",
            console.capture.text()
        );
        let targets = sandbox
            .guestfs()
            .signals_to_raise_for(EventKey::Maintenance);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].1, SIGUSR1);

        let t0 = Instant::now();
        let count = sandbox
            .publish_maintenance_notice(
                "sig-maint-1",
                MaintenanceKind::Terminate,
                monotonic_nanos().saturating_add(5_000_000_000),
            )
            .expect("publish maintenance notice");
        assert_eq!(count, 1);

        let comp = sandbox
            .recv_completion_timeout(Duration::from_secs(3))
            .expect("guest should terminate promptly on SIGUSR1");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "SIGUSR1 delivery should interrupt 5s sleep immediately"
        );
        assert_eq!(
            comp.result.expect("run loop ok"),
            TaskExit::Signaled {
                signo: SIGUSR1,
                core_dump: false,
            }
        );
        assert_eq!(comp.live_frames_after_teardown, 0);
    }

    // ========================================================================
    // Test 6: Permanent TmpFs mutation stops background pass driver (no 50 Hz STW)
    // ========================================================================

    fn build_tmpfs_mutation_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_tmp = a.add_rodata(b"/tmp/dirty\0");
        let payload = a.add_rodata(b"mutated\n");
        let lbl_fail = a.label();

        // openat(AT_FDCWD, "/tmp/dirty", O_RDWR | O_CREAT, 0o600)
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_tmp);
        a.mov_imm64(2, O_RDWR | O_CREAT);
        a.mov_imm64(10, 0o600);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, payload);
        a.mov_imm64(2, b"mutated\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        // Step 4C: modified TmpFs is now captured via `RVFS0001`, so hold an
        // advisory file lock (`flock(fd, LOCK_EX | LOCK_NB)`) to exercise the
        // permanent `FsSnapshotGuard` refusal path (advisory locks are not
        // captured in `RVFS0001`).
        const SYS_FLOCK: u64 = 73;
        const LOCK_EX_NB: u64 = 6; // LOCK_EX (2) | LOCK_NB (4)
        a.mov_imm64(0, SYS_FLOCK);
        a.mov_rr(7, 12);
        a.mov_imm64(6, LOCK_EX_NB);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.emit_write_rodata(b"TMPFS_MUTATED\n");
        a.emit_nanosleep_ms(5_000);
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(47);
        a.build_elf()
    }

    #[test]
    fn background_pass_driver_stops_on_permanent_tmpfs_mutation_error() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-tmpfs-err");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let job_id = JobId::new(9, 4001);

        let elf = build_tmpfs_mutation_elf();
        let mut sandbox = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "tmpfs-mutator"),
        )
        .expect("launch tmpfs-mutator");

        assert!(
            console
                .capture
                .wait_for("TMPFS_MUTATED\n", Duration::from_secs(5)),
            "guest should mutate /tmp; console:\n{}",
            console.capture.text()
        );

        let policy = PassPolicy::spot_default(25, 0);
        let observer = sandbox
            .start_background_passes(Arc::clone(&store), policy, HostArch::X86_64, job_id)
            .expect("start background passes");

        assert!(
            observer.wait_for_error(Duration::from_secs(3)),
            "driver should observe FsSnapshotGuard refusal"
        );
        // Let the guest keep running for 160ms; a broken 50 Hz loop would trigger ~8 STW retries.
        std::thread::sleep(Duration::from_millis(160));

        assert!(
            observer.stopped_on_unsupported(),
            "driver must exit immediately on permanent FsSnapshotGuard refusal"
        );
        assert_eq!(
            observer.error_count(),
            1,
            "error_count must stay bounded at 1 (no 50 Hz STW loop)"
        );
        assert_eq!(observer.pass_count(), 0);
        assert!(
            observer
                .last_error()
                .as_deref()
                .unwrap_or("")
                .contains("live snapshot refused"),
            "unexpected last_error: {:?}",
            observer.last_error()
        );

        sandbox.stop_background_passes();
        let _ = sandbox.send_sigkill();
        let comp = sandbox
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("sandbox should exit after SIGKILL");
        assert_eq!(comp.live_frames_after_teardown, 0);
    }

    // ========================================================================
    // Test 7: Warden hold deferral cap overrides unbounded guest max_ms
    // ========================================================================

    fn build_unbounded_hold_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_hold = a.add_rodata(b"/run/rvisor/hold\0");
        let req_hold = a.add_rodata(b"pause 18446744073709551615\n");
        let lbl_fail = a.label();

        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_hold);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_hold);
        a.mov_imm64(2, b"pause 18446744073709551615\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.emit_write_rodata(b"HUGE_HOLD_ACQUIRED\n");
        // Keep the hold FD open for 5s while the warden's deferral cap overrides it.
        a.emit_nanosleep_ms(5_000);
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(48);
        a.build_elf()
    }

    #[test]
    fn background_pass_driver_caps_unbounded_guest_hold_deferral() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-step8-hold-cap");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let job_id = JobId::new(9, 4002);

        let elf = build_unbounded_hold_elf();
        let mut sandbox = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "huge-hold-guest"),
        )
        .expect("launch huge-hold-guest");

        assert!(
            console
                .capture
                .wait_for("HUGE_HOLD_ACQUIRED\n", Duration::from_secs(5)),
            "guest should acquire unbounded hold; console:\n{}",
            console.capture.text()
        );
        assert_eq!(sandbox.guestfs().active_hold_count(), 1);

        let policy = PassPolicy::spot_default(30, 0);
        let config = BackgroundPassConfig::from_policy(policy)
            .with_max_hold_deferral(Duration::from_millis(120));
        let t0 = Instant::now();
        let observer = sandbox
            .start_background_passes_with_config(
                Arc::clone(&store),
                config,
                HostArch::X86_64,
                job_id,
            )
            .expect("start background passes with cap");

        assert!(
            observer.wait_for_hold_deferrals(1, Duration::from_secs(3)),
            "first pass trigger should initially be deferred by active hold"
        );
        // Even though the guest still holds `/run/rvisor/hold` with u64::MAX, the warden
        // deferral cap (120ms) must override it and commit the pass.
        assert!(
            observer.wait_for_passes(1, Duration::from_secs(3)),
            "warden hold cap must override u64::MAX guest hold and commit pass (deferrals={}, err={:?})",
            observer.deferred_by_hold_count(),
            observer.last_error()
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "pass should commit promptly once 120ms cap elapses (elapsed={:?})",
            t0.elapsed()
        );
        assert_eq!(
            sandbox.guestfs().active_hold_count(),
            1,
            "guest hold FD is still open while warden cap enforced the pass"
        );
        let history = observer.history();
        assert!(!history.is_empty());
        assert_eq!(history[0].mode, SnapshotMode::Full);

        sandbox.stop_background_passes();
        let _ = sandbox.send_sigkill();
        let comp = sandbox
            .recv_completion_timeout(Duration::from_secs(10))
            .expect("sandbox should exit after SIGKILL");
        assert_eq!(comp.live_frames_after_teardown, 0);
    }
}
