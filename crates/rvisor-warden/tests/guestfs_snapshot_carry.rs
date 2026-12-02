#![forbid(unsafe_code)]

//! End-to-end live snapshot/restore tests for Issue #659:
//! carrying open `/run/rvisor/*` FDs, `/run/rvisor/signal` registrations,
//! active `/run/rvisor/hold` records, and pending `/run/rvisor/snapshot`
//! transactions across both `RestoreMode::Resume` and `RestoreMode::Clone`.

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
    use rvisor_kernel_abi::signal::{SIGUSR1, SIGUSR2};
    use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden::guestfs_bridge::parse_blob_id_hex;
    use rvisor_warden::image::ResolvedColdBoot;
    use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
    use rvisor_warden_guestfs::format_job_id;
    use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

    const PAGE_SIZE: usize = 4096;

    // Linux x86-64 syscall numbers.
    const SYS_READ: u64 = 0;
    const SYS_WRITE: u64 = 1;
    const SYS_CLOSE: u64 = 3;
    const SYS_LSEEK: u64 = 8;
    const SYS_DUP2: u64 = 33;
    const SYS_NANOSLEEP: u64 = 35;
    const SYS_FCNTL: u64 = 72;
    const SYS_EXIT_GROUP: u64 = 231;
    const SYS_OPENAT: u64 = 257;
    const SYS_PRLIMIT64: u64 = 302;
    const RLIMIT_NOFILE: u64 = 7;

    const AT_FDCWD: u64 = (-100i64) as u64;
    const O_RDONLY: u64 = 0;
    const O_RDWR: u64 = 2;
    const O_CLOEXEC: u64 = 0o200_0000;
    const F_GETFD: u64 = 1;
    const FD_CLOEXEC: i32 = 1;
    const SEEK_SET: u64 = 0;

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
            let sink = Arc::clone(&capture);
            set_console_sink(Some(Arc::new(move |bytes| sink.push(bytes))));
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

    fn cold_boot(elf_bytes: Vec<u8>, name: &str) -> ResolvedColdBoot {
        ResolvedColdBoot {
            elf_bytes,
            argv: vec![format!("/{name}").into_bytes()],
            envp: Vec::new(),
            execfn: format!("/{name}").into_bytes(),
            rootfs: None,
            tty: false,
        }
    }

    const TEXT_VADDR: u64 = 0x0040_0000;
    const TEXT_FILE_OFFSET: u64 = PAGE_SIZE as u64;

    struct X86Asm {
        code: Vec<u8>,
        rodata: Vec<u8>,
        labels: Vec<Option<usize>>,
        rel32_fixups: Vec<(usize, usize)>,
        rodata_fixups: Vec<(usize, usize)>,
    }

    impl X86Asm {
        fn new() -> Self {
            Self {
                code: Vec::new(),
                rodata: Vec::new(),
                labels: Vec::new(),
                rel32_fixups: Vec::new(),
                rodata_fixups: Vec::new(),
            }
        }

        fn label(&mut self) -> usize {
            let id = self.labels.len();
            self.labels.push(None);
            id
        }

        fn bind(&mut self, lbl: usize) {
            assert!(self.labels[lbl].is_none());
            self.labels[lbl] = Some(self.code.len());
        }

        fn add_rodata(&mut self, bytes: &[u8]) -> usize {
            let off = self.rodata.len();
            self.rodata.extend_from_slice(bytes);
            off
        }

        fn rex(w: bool, r: u8, x: u8, b: u8) -> u8 {
            0x40 | (u8::from(w) << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (b >> 3)
        }

        fn mov_imm64(&mut self, reg: u8, val: u64) {
            self.code.push(Self::rex(true, 0, 0, reg));
            self.code.push(0xb8 | (reg & 7));
            self.code.extend_from_slice(&val.to_le_bytes());
        }

        fn mov_rr(&mut self, dst: u8, src: u8) {
            self.code.push(Self::rex(true, src, 0, dst));
            self.code.push(0x89);
            self.code.push(0xc0 | ((src & 7) << 3) | (dst & 7));
        }

        fn sub_rsp_imm32(&mut self, imm: i32) {
            self.code.extend_from_slice(&[0x48, 0x81, 0xec]);
            self.code.extend_from_slice(&imm.to_le_bytes());
        }

        fn add_rsp_imm32(&mut self, imm: i32) {
            self.code.extend_from_slice(&[0x48, 0x81, 0xc4]);
            self.code.extend_from_slice(&imm.to_le_bytes());
        }

        fn lea_rsp_off(&mut self, dst: u8, off: i32) {
            self.code.push(Self::rex(true, dst, 0, 4));
            self.code.push(0x8d);
            self.code.push(0x84 | ((dst & 7) << 3));
            self.code.push(0x24);
            self.code.extend_from_slice(&off.to_le_bytes());
        }

        fn lea_rodata(&mut self, dst: u8, ro_off: usize) {
            self.code.push(Self::rex(true, dst, 0, 0));
            self.code.push(0x8d);
            self.code.push(0x05 | ((dst & 7) << 3));
            let patch = self.code.len();
            self.code.extend_from_slice(&0i32.to_le_bytes());
            self.rodata_fixups.push((patch, ro_off));
        }

        fn store_rsp_off(&mut self, off: i32, src: u8) {
            self.code.push(Self::rex(true, src, 0, 4));
            self.code.push(0x89);
            self.code.push(0x84 | ((src & 7) << 3));
            self.code.push(0x24);
            self.code.extend_from_slice(&off.to_le_bytes());
        }

        fn cmp_rax_imm32(&mut self, imm: i32) {
            self.code.extend_from_slice(&[0x48, 0x3d]);
            self.code.extend_from_slice(&imm.to_le_bytes());
        }

        fn jmp(&mut self, lbl: usize) {
            self.code.push(0xe9);
            let patch = self.code.len();
            self.code.extend_from_slice(&0i32.to_le_bytes());
            self.rel32_fixups.push((patch, lbl));
        }

        fn je(&mut self, lbl: usize) {
            self.code.extend_from_slice(&[0x0f, 0x84]);
            let patch = self.code.len();
            self.code.extend_from_slice(&0i32.to_le_bytes());
            self.rel32_fixups.push((patch, lbl));
        }

        fn jne(&mut self, lbl: usize) {
            self.code.extend_from_slice(&[0x0f, 0x85]);
            let patch = self.code.len();
            self.code.extend_from_slice(&0i32.to_le_bytes());
            self.rel32_fixups.push((patch, lbl));
        }

        fn jl(&mut self, lbl: usize) {
            self.code.extend_from_slice(&[0x0f, 0x8c]);
            let patch = self.code.len();
            self.code.extend_from_slice(&0i32.to_le_bytes());
            self.rel32_fixups.push((patch, lbl));
        }

        fn syscall(&mut self) {
            self.code.extend_from_slice(&[0x0f, 0x05]);
        }

        fn emit_write_rodata(&mut self, msg: &[u8]) {
            let off = self.add_rodata(msg);
            self.mov_imm64(0, SYS_WRITE);
            self.mov_imm64(7, 1);
            self.lea_rodata(6, off);
            self.mov_imm64(2, msg.len() as u64);
            self.syscall();
        }

        fn emit_nanosleep_ms(&mut self, ms: u64) {
            self.sub_rsp_imm32(16);
            self.mov_imm64(0, ms / 1000);
            self.store_rsp_off(0, 0);
            self.mov_imm64(0, (ms % 1000) * 1_000_000);
            self.store_rsp_off(8, 0);
            self.mov_imm64(0, SYS_NANOSLEEP);
            self.lea_rsp_off(7, 0);
            self.mov_imm64(6, 0);
            self.syscall();
            self.add_rsp_imm32(16);
        }

        fn emit_exit(&mut self, code: u64) {
            self.mov_imm64(0, SYS_EXIT_GROUP);
            self.mov_imm64(7, code);
            self.syscall();
        }

        fn build_elf(mut self) -> Vec<u8> {
            while !self.code.len().is_multiple_of(16) {
                self.code.push(0x90);
            }
            let rodata_base = self.code.len();
            for (patch, lbl) in self.rel32_fixups {
                let target = self.labels[lbl].expect("unbound label");
                let rel = (target as isize) - ((patch + 4) as isize);
                self.code[patch..patch + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            for (patch, ro_off) in self.rodata_fixups {
                let target = rodata_base + ro_off;
                let rel = (target as isize) - ((patch + 4) as isize);
                self.code[patch..patch + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }

            let mut seg = self.code;
            seg.extend_from_slice(&self.rodata);
            let seg_size = seg.len() as u64;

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
                e_entry: TEXT_VADDR,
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
                p_offset: TEXT_FILE_OFFSET,
                p_vaddr: TEXT_VADDR,
                p_paddr: TEXT_VADDR,
                p_filesz: seg_size,
                p_memsz: seg_size,
                p_align: PAGE_SIZE as u64,
            };

            let mut elf = vec![0u8; TEXT_FILE_OFFSET as usize + seg.len()];
            elf[..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            elf[TEXT_FILE_OFFSET as usize..].copy_from_slice(&seg);
            elf
        }
    }

    /// Guest that keeps `/run/rvisor/events` (`O_CLOEXEC`), `/run/rvisor/hold` (`pause 5000`),
    /// and `/run/rvisor/snapshot` open across a guest-initiated live snapshot, then verifies:
    /// 1. Original `snap_fd` is still open and returns the resolved transaction response.
    /// 2. A second `write()` on `snap_fd` returns `-EBUSY` (`-16`).
    /// 3. Original `hold_fd` still reports `"pause 5000\n"` when read.
    /// 4. Original `events_fd` still has `FD_CLOEXEC` set and reads updated counters.
    fn build_carry_fds_and_hold_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_events = a.add_rodata(b"/run/rvisor/events\0");
        let path_hold = a.add_rodata(b"/run/rvisor/hold\0");
        let req_hold = a.add_rodata(b"pause 5000\n");
        let path_snap = a.add_rodata(b"/run/rvisor/snapshot\0");
        let req_snap = a.add_rodata(b"action snapshot\nmode full\n");

        let lbl_retry = a.label();
        let lbl_sleep = a.label();
        let lbl_fail_generic = a.label();
        let lbl_fail_ebusy = a.label();
        let lbl_fail_cloexec = a.label();

        // Reserve 512-byte I/O buffer on stack.
        a.sub_rsp_imm32(512);

        // 1. r14 = open("/run/rvisor/events", O_RDONLY | O_CLOEXEC)
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_events);
        a.mov_imm64(2, O_RDONLY | O_CLOEXEC);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(14, 0);

        // 2. r15 = open("/run/rvisor/hold", O_RDWR); write("pause 5000\n")
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_hold);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(15, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 15);
        a.lea_rodata(6, req_hold);
        a.mov_imm64(2, b"pause 5000\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);

        // 3. r12 = open("/run/rvisor/snapshot", O_RDWR); write("action snapshot\nmode full\n")
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_snap);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_snap);
        a.mov_imm64(2, b"action snapshot\nmode full\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);

        // 4. Poll read(r12) until ready (> 0). Any negative errno other than -EAGAIN fails.
        a.bind(lbl_retry);
        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(-11); // -EAGAIN
        a.je(lbl_sleep);
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(13, 0); // r13 = bytes read

        a.emit_write_rodata(b"SNAP_RESP:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        // 5. Verify second write on original snap_fd returns -EBUSY (-16).
        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, req_snap);
        a.mov_imm64(2, b"action snapshot\nmode full\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(-16); // -EBUSY
        a.jne(lbl_fail_ebusy);
        a.emit_write_rodata(b"EBUSY_OK\n");

        // 6. Read original hold_fd from offset 0 and print its content.
        a.mov_imm64(0, SYS_LSEEK);
        a.mov_rr(7, 15);
        a.mov_imm64(6, 0);
        a.mov_imm64(2, SEEK_SET);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 15);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(13, 0);

        a.emit_write_rodata(b"HOLD_CONTENT:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        // 7. Verify fcntl(events_fd, F_GETFD) == FD_CLOEXEC (1).
        a.mov_imm64(0, SYS_FCNTL);
        a.mov_rr(7, 14);
        a.mov_imm64(6, F_GETFD);
        a.mov_imm64(2, 0);
        a.syscall();
        a.cmp_rax_imm32(FD_CLOEXEC);
        a.jne(lbl_fail_cloexec);
        a.emit_write_rodata(b"CLOEXEC_OK\n");

        // 8. Read original events_fd from offset 0 and print its content.
        a.mov_imm64(0, SYS_LSEEK);
        a.mov_rr(7, 14);
        a.mov_imm64(6, 0);
        a.mov_imm64(2, SEEK_SET);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 14);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 512);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail_generic);
        a.mov_rr(13, 0);

        a.emit_write_rodata(b"EVENTS_CONTENT:\n");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        // Close all three FDs and exit 0.
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 15);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 14);
        a.syscall();
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.emit_write_rodata(b"CARRY_DONE\n");
        a.emit_exit(0);

        a.bind(lbl_sleep);
        a.emit_nanosleep_ms(5);
        a.jmp(lbl_retry);

        a.bind(lbl_fail_generic);
        a.emit_exit(42);
        a.bind(lbl_fail_ebusy);
        a.emit_exit(43);
        a.bind(lbl_fail_cloexec);
        a.emit_exit(44);
        a.build_elf()
    }

    #[test]
    fn guestfs_carry_open_fds_holds_and_pending_tx_across_resume_and_clone() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-guestfs-carry-659");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(6, 590);

        let elf = build_carry_fds_and_hold_elf();
        let mut parent =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "carry-guest"))
                .expect("launch carry-guest");
        let tx_backend = parent
            .attach_snapshot_tx_backend(Arc::clone(&store), HostArch::X86_64, orig_job)
            .expect("attach snapshot tx backend");

        let pcomp = parent
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("parent should complete");
        let parent_out = console.capture.text();
        assert_eq!(
            pcomp.result.expect("parent run loop ok"),
            TaskExit::GroupExited(0),
            "parent console:\n{parent_out}"
        );
        assert_eq!(pcomp.live_frames_after_teardown, 0);
        assert!(parent_out.contains("EBUSY_OK"), "parent:\n{parent_out}");
        assert!(parent_out.contains("pause 5000"), "parent:\n{parent_out}");
        assert!(parent_out.contains("CLOEXEC_OK"), "parent:\n{parent_out}");
        assert!(parent_out.contains("CARRY_DONE"), "parent:\n{parent_out}");

        let digest_hex = parent_out
            .lines()
            .find_map(|line| line.strip_prefix("manifest_digest "))
            .expect("manifest_digest present in parent output");
        let manifest_id = parse_blob_id_hex(digest_hex).expect("valid BlobId");
        assert_eq!(tx_backend.last_manifest_id(), Some(manifest_id));

        // --- 1. Restore in Resume mode ---
        console.capture.clear();
        let (mut resumed, rinfo) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("resume restore");
        assert_eq!(rinfo.manifest_id, manifest_id);
        assert!(rinfo.manifest.guestfs_state.is_some());

        let rcomp = resumed
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("resumed guest should complete");
        let resume_out = console.capture.text();
        assert_eq!(
            rcomp.result.expect("resumed run loop ok"),
            TaskExit::GroupExited(0),
            "resumed console:\n{resume_out}"
        );
        assert_eq!(rcomp.live_frames_after_teardown, 0);
        assert!(
            resume_out.contains("role parent") && resume_out.contains("outcome resumed"),
            "resumed guest should read resolved resumed outcome from original snap_fd:\n{resume_out}"
        );
        assert!(
            resume_out.contains(&format!("manifest_digest {digest_hex}")),
            "resumed guest should see manifest digest:\n{resume_out}"
        );
        assert!(
            resume_out.contains("EBUSY_OK"),
            "second write on restored snap_fd must return EBUSY:\n{resume_out}"
        );
        assert!(
            resume_out.contains("pause 5000"),
            "active hold must survive across resume:\n{resume_out}"
        );
        assert!(
            resume_out.contains("CLOEXEC_OK"),
            "O_CLOEXEC must be preserved on restored events_fd:\n{resume_out}"
        );
        assert!(
            resume_out.contains("resumed 1"),
            "restored events_fd must read resumed 1:\n{resume_out}"
        );
        assert!(resume_out.contains("CARRY_DONE"), "resumed:\n{resume_out}");

        // --- 2. Restore in Clone mode ---
        console.capture.clear();
        let clone_job = JobId::new(6, 591);
        let (mut cloned, cinfo) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &manifest_id,
            RestoreOptions::clone_sandbox(1, clone_job, None),
        )
        .expect("clone restore");
        assert_eq!(cinfo.effective_job_id, clone_job);
        assert!(cinfo.sandbox_epoch > rinfo.sandbox_epoch);

        let ccomp = cloned
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("cloned guest should complete");
        let clone_out = console.capture.text();
        assert_eq!(
            ccomp.result.expect("cloned run loop ok"),
            TaskExit::GroupExited(0),
            "cloned console:\n{clone_out}"
        );
        assert_eq!(ccomp.live_frames_after_teardown, 0);
        assert!(
            clone_out.contains("role clone") && clone_out.contains("outcome cloned"),
            "cloned guest should read resolved cloned outcome from original snap_fd:\n{clone_out}"
        );
        assert!(
            clone_out.contains(&format!("job_id {}", format_job_id(clone_job))),
            "cloned guest should see new clone job_id:\n{clone_out}"
        );
        assert!(
            clone_out.contains("EBUSY_OK"),
            "second write on cloned snap_fd must return EBUSY:\n{clone_out}"
        );
        assert!(
            clone_out.contains("pause 5000"),
            "active hold must survive across clone:\n{clone_out}"
        );
        assert!(
            clone_out.contains("CLOEXEC_OK"),
            "O_CLOEXEC must be preserved on cloned events_fd:\n{clone_out}"
        );
        assert!(
            clone_out.contains("cloned 1"),
            "cloned events_fd must read cloned 1:\n{clone_out}"
        );
        assert!(clone_out.contains("CARRY_DONE"), "cloned:\n{clone_out}");
    }

    /// Guest that registers `resumed USR1` and `cloned USR2` via `/run/rvisor/signal`,
    /// prints `SIG_ARMED\n`, and sleeps 5 seconds waiting for restore/clone signal delivery.
    fn build_signal_carry_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_sig = a.add_rodata(b"/run/rvisor/signal\0");
        let req_sig = a.add_rodata(b"resumed USR1\ncloned USR2\n");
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
        a.mov_imm64(2, b"resumed USR1\ncloned USR2\n".len() as u64);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        a.emit_write_rodata(b"SIG_ARMED\n");
        a.emit_nanosleep_ms(5_000);
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.emit_exit(45);
        a.build_elf()
    }

    #[test]
    fn guestfs_carry_signal_registrations_deliver_on_resume_and_clone() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-guestfs-sig-carry-659");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(6, 592);

        let elf = build_signal_carry_elf();
        let mut parent = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "sig-carry-guest"),
        )
        .expect("launch sig-carry-guest");

        assert!(
            console
                .capture
                .wait_for("SIG_ARMED\n", Duration::from_secs(5)),
            "guest should arm /run/rvisor/signal; console:\n{}",
            console.capture.text()
        );

        let committed = parent
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(orig_job, HostArch::X86_64),
            )
            .expect("live snapshot after signal registration");
        assert!(committed.manifest.guestfs_state.is_some());

        let _ = parent.send_sigkill();
        let pcomp = parent
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("parent teardown");
        assert_eq!(pcomp.live_frames_after_teardown, 0);

        // 1. Resume restore -> automatic SIGUSR1 delivery!
        let t0 = Instant::now();
        let (mut resumed, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("resume restore");
        let rcomp = resumed
            .recv_completion_timeout(Duration::from_secs(3))
            .expect("resumed guest should terminate immediately on SIGUSR1");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "SIGUSR1 should interrupt 5s sleep immediately"
        );
        assert_eq!(
            rcomp.result.expect("resumed run loop ok"),
            TaskExit::Signaled {
                signo: SIGUSR1,
                core_dump: false,
            }
        );
        assert_eq!(rcomp.live_frames_after_teardown, 0);

        // 2. Clone restore -> automatic SIGUSR2 delivery!
        let t1 = Instant::now();
        let clone_job = JobId::new(6, 593);
        let (mut cloned, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::clone_sandbox(1, clone_job, None),
        )
        .expect("clone restore");
        let ccomp = cloned
            .recv_completion_timeout(Duration::from_secs(3))
            .expect("cloned guest should terminate immediately on SIGUSR2");
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "SIGUSR2 should interrupt 5s sleep immediately"
        );
        assert_eq!(
            ccomp.result.expect("cloned run loop ok"),
            TaskExit::Signaled {
                signo: SIGUSR2,
                core_dump: false,
            }
        );
        assert_eq!(ccomp.live_frames_after_teardown, 0);
    }

    /// Guest that opens `/run/rvisor/events`, moves it to high FD 64 via `dup2`,
    /// lowers `RLIMIT_NOFILE` to 16 via `prlimit64`, prints `NOFILE_READY\n`,
    /// sleeps briefly for snapshot, and after restore reads FD 64 to prove it
    /// survived restoration despite the lowered `RLIMIT_NOFILE`.
    fn build_high_fd_lowered_nofile_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_events = a.add_rodata(b"/run/rvisor/events\0");
        let lbl_fail = a.label();

        // Reserve stack space: [rsp..rsp+16] = rlimit64, [rsp+32..rsp+288] = read buffer
        a.sub_rsp_imm32(320);

        // openat(AT_FDCWD, "/run/rvisor/events", O_RDONLY, 0)
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_events);
        a.mov_imm64(2, O_RDONLY);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        // dup2(events_fd, 64)
        a.mov_imm64(0, SYS_DUP2);
        a.mov_rr(7, 12);
        a.mov_imm64(6, 64);
        a.syscall();
        a.cmp_rax_imm32(64);
        a.jl(lbl_fail);

        // close(events_fd)
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        // prlimit64(0, RLIMIT_NOFILE, {cur: 16, max: 64}, NULL)
        a.mov_imm64(0, 16);
        a.store_rsp_off(0, 0);
        a.mov_imm64(0, 64);
        a.store_rsp_off(8, 0);
        a.mov_imm64(0, SYS_PRLIMIT64);
        a.mov_imm64(7, 0);
        a.mov_imm64(6, RLIMIT_NOFILE);
        a.lea_rsp_off(2, 0);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.emit_write_rodata(b"NOFILE_READY\n");
        a.emit_nanosleep_ms(200);

        // After restore, read from high FD 64 and write contents to stdout.
        a.mov_imm64(0, SYS_READ);
        a.mov_imm64(7, 64);
        a.lea_rsp_off(6, 32);
        a.mov_imm64(2, 256);
        a.syscall();
        a.cmp_rax_imm32(1);
        a.jl(lbl_fail);
        a.mov_rr(2, 0);
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 32);
        a.syscall();

        a.emit_write_rodata(b"HIGH_FD_OK\n");
        a.add_rsp_imm32(320);
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.add_rsp_imm32(320);
        a.emit_exit(46);
        a.build_elf()
    }

    #[test]
    fn guestfs_restore_preserves_high_fd_after_lowered_rlimit_nofile() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-guestfs-nofile-659");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(6, 594);

        let elf = build_high_fd_lowered_nofile_elf();
        let mut parent = RunningSandbox::launch_on_backend(
            PlatformBackend::Auto,
            cold_boot(elf, "nofile-guest"),
        )
        .expect("launch nofile-guest");

        assert!(
            console
                .capture
                .wait_for("NOFILE_READY\n", Duration::from_secs(5)),
            "guest should open fd 64 and lower RLIMIT_NOFILE; console:\n{}",
            console.capture.text()
        );

        let committed = parent
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(orig_job, HostArch::X86_64),
            )
            .expect("live snapshot with high guestfs fd and lowered RLIMIT_NOFILE");
        assert!(committed.manifest.guestfs_state.is_some());

        let _ = parent.send_sigkill();
        let pcomp = parent
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("parent teardown");
        assert_eq!(pcomp.live_frames_after_teardown, 0);

        console.capture.clear();
        let (mut resumed, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("resume restore with high fd above lowered RLIMIT_NOFILE");
        let rcomp = resumed
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("resumed completion");
        let out = console.capture.text();
        assert_eq!(
            rcomp.result.expect("resumed run loop ok"),
            TaskExit::GroupExited(0),
            "resumed console:\n{out}"
        );
        assert_eq!(rcomp.live_frames_after_teardown, 0);
        assert!(
            out.contains("resumed 1") && out.contains("HIGH_FD_OK"),
            "resumed guest should read fd 64 successfully:\n{out}"
        );
    }

    #[test]
    fn attach_snapshot_tx_backend_dispatches_preexisting_pending_tx() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-guestfs-preexisting-tx-659");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(6, 595);

        let elf = build_carry_fds_and_hold_elf();
        let mut parent =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "carry-guest"))
                .expect("launch carry-guest");

        // Deterministically wait until the guest has already submitted its snapshot
        // transaction under the default PendingTxBackend before attaching the live
        // snapshot tx backend.
        let deadline = Instant::now() + Duration::from_secs(5);
        while parent.guestfs().pending_transactions().is_empty() {
            assert!(
                Instant::now() < deadline,
                "guest should submit /run/rvisor/snapshot before backend attach; console:\n{}",
                console.capture.text()
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        let tx_backend = parent
            .attach_snapshot_tx_backend(Arc::clone(&store), HostArch::X86_64, orig_job)
            .expect("attach snapshot tx backend");

        let pcomp = parent
            .recv_completion_timeout(Duration::from_secs(15))
            .expect("parent should complete after pre-attach pending tx dispatch");
        let parent_out = console.capture.text();
        assert_eq!(
            pcomp.result.expect("parent run loop ok"),
            TaskExit::GroupExited(0),
            "parent console:\n{parent_out}"
        );
        assert_eq!(pcomp.live_frames_after_teardown, 0);
        assert!(parent_out.contains("EBUSY_OK"), "parent:\n{parent_out}");
        assert!(parent_out.contains("pause 5000"), "parent:\n{parent_out}");
        assert!(parent_out.contains("CLOEXEC_OK"), "parent:\n{parent_out}");
        assert!(parent_out.contains("CARRY_DONE"), "parent:\n{parent_out}");

        let digest_hex = parent_out
            .lines()
            .find_map(|line| line.strip_prefix("manifest_digest "))
            .expect("manifest_digest present in parent output");
        let manifest_id = parse_blob_id_hex(digest_hex).expect("valid BlobId");
        assert_eq!(tx_backend.last_manifest_id(), Some(manifest_id));
    }

    /// Guest that verifies `/run/rvisor/ready` reads `0\n`, writes `1\n`, verifies `1\n`,
    /// closes the FD (so no guestfs FDs stay open), prints `READY_SET\n`, sleeps briefly
    /// for a live snapshot, then re-opens `/run/rvisor/ready` and prints its contents.
    fn build_ready_carry_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let path_ready = a.add_rodata(b"/run/rvisor/ready\0");
        let payload_one = a.add_rodata(b"1\n");
        let lbl_fail = a.label();

        a.sub_rsp_imm32(64);

        // openat(AT_FDCWD, "/run/rvisor/ready", O_RDWR, 0)
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_ready);
        a.mov_imm64(2, O_RDWR);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        // Read initial value ("0\n") and print "BEFORE:<val>"
        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 16);
        a.syscall();
        a.cmp_rax_imm32(2);
        a.jne(lbl_fail);
        a.mov_rr(13, 0);
        a.emit_write_rodata(b"BEFORE:");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        // Write "1\n" to /run/rvisor/ready
        a.mov_imm64(0, SYS_WRITE);
        a.mov_rr(7, 12);
        a.lea_rodata(6, payload_one);
        a.mov_imm64(2, 2);
        a.syscall();
        a.cmp_rax_imm32(2);
        a.jne(lbl_fail);

        // Rewind and verify "1\n" before snapshot
        a.mov_imm64(0, SYS_LSEEK);
        a.mov_rr(7, 12);
        a.mov_imm64(6, 0);
        a.mov_imm64(2, SEEK_SET);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 16);
        a.syscall();
        a.cmp_rax_imm32(2);
        a.jne(lbl_fail);
        a.mov_rr(13, 0);
        a.emit_write_rodata(b"SET:");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        // Close FD so snapshot captures ready=true even with zero open guestfs FDs.
        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();

        a.emit_write_rodata(b"READY_SET\n");
        a.emit_nanosleep_ms(300);

        // After restore, open /run/rvisor/ready fresh and print "AFTER:<val>".
        a.mov_imm64(0, SYS_OPENAT);
        a.mov_imm64(7, AT_FDCWD);
        a.lea_rodata(6, path_ready);
        a.mov_imm64(2, O_RDONLY);
        a.mov_imm64(10, 0);
        a.syscall();
        a.cmp_rax_imm32(0);
        a.jl(lbl_fail);
        a.mov_rr(12, 0);

        a.mov_imm64(0, SYS_READ);
        a.mov_rr(7, 12);
        a.lea_rsp_off(6, 0);
        a.mov_imm64(2, 16);
        a.syscall();
        a.cmp_rax_imm32(2);
        a.jne(lbl_fail);
        a.mov_rr(13, 0);
        a.emit_write_rodata(b"AFTER:");
        a.mov_imm64(0, SYS_WRITE);
        a.mov_imm64(7, 1);
        a.lea_rsp_off(6, 0);
        a.mov_rr(2, 13);
        a.syscall();

        a.mov_imm64(0, SYS_CLOSE);
        a.mov_rr(7, 12);
        a.syscall();
        a.add_rsp_imm32(64);
        a.emit_exit(0);

        a.bind(lbl_fail);
        a.add_rsp_imm32(64);
        a.emit_exit(47);
        a.build_elf()
    }

    #[test]
    fn guestfs_carry_ready_state_across_resume_and_clone() {
        let console = ConsoleTestGuard::install();
        let tmp = TempDirGuard::new("rvisor-guestfs-ready-carry");
        let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(tmp.path()).unwrap());
        let orig_job = JobId::new(6, 596);

        let elf = build_ready_carry_elf();
        let mut parent =
            RunningSandbox::launch_on_backend(PlatformBackend::Auto, cold_boot(elf, "ready-carry"))
                .expect("launch ready-carry");

        assert!(
            console
                .capture
                .wait_for("READY_SET\n", Duration::from_secs(5)),
            "guest should declare readiness; console:\n{}",
            console.capture.text()
        );
        let pre_out = console.capture.text();
        assert!(pre_out.contains("BEFORE:0\n"), "console:\n{pre_out}");
        assert!(pre_out.contains("SET:1\n"), "console:\n{pre_out}");
        assert!(parent.guestfs().is_ready());

        let committed = parent
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(orig_job, HostArch::X86_64),
            )
            .expect("live snapshot after ready=1");
        assert!(committed.manifest.guestfs_state.is_some());

        let _ = parent.send_sigkill();
        let pcomp = parent
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("parent teardown");
        assert_eq!(pcomp.live_frames_after_teardown, 0);

        // 1. Resume restore -> /run/rvisor/ready still reads 1\n.
        console.capture.clear();
        let (mut resumed, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(1),
        )
        .expect("resume restore");
        assert!(resumed.guestfs().is_ready());
        let rcomp = resumed
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("resumed completion");
        let resume_out = console.capture.text();
        assert_eq!(
            rcomp.result.expect("resumed run loop ok"),
            TaskExit::GroupExited(0),
            "resumed console:\n{resume_out}"
        );
        assert_eq!(rcomp.live_frames_after_teardown, 0);
        assert!(resume_out.contains("AFTER:1\n"), "resumed:\n{resume_out}");

        // 2. Clone restore -> /run/rvisor/ready still reads 1\n.
        console.capture.clear();
        let clone_job = JobId::new(6, 597);
        let (mut cloned, _) = RunningSandbox::restore_on_backend(
            PlatformBackend::Auto,
            &store,
            &committed.manifest_id,
            RestoreOptions::clone_sandbox(1, clone_job, None),
        )
        .expect("clone restore");
        assert!(cloned.guestfs().is_ready());
        let ccomp = cloned
            .recv_completion_timeout(Duration::from_secs(5))
            .expect("cloned completion");
        let clone_out = console.capture.text();
        assert_eq!(
            ccomp.result.expect("cloned run loop ok"),
            TaskExit::GroupExited(0),
            "cloned console:\n{clone_out}"
        );
        assert_eq!(ccomp.live_frames_after_teardown, 0);
        assert!(clone_out.contains("AFTER:1\n"), "cloned:\n{clone_out}");
    }
}
