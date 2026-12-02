#![forbid(unsafe_code)]

//! Head-to-head benchmark settling M3 Decision 2:
//! **Pre-started idle `rvisor-warden` pool vs fresh `rvisor-warden` spawn**
//! on both cold boot (`StartColdBoot`) and 4 MiB live-snapshot clone
//! (`StartFromManifest(Clone)`), over the real `--control-socket` wire protocol,
//! plus `/proc/<pid>/smaps_rollup` idle pool memory cost across 10 simultaneous
//! idle wardens.
//!
//! Build and run optimised:
//! ```text
//! cargo build --release --bin rvisor-warden && cargo bench -p rvisor-warden --bench warden_spawn_vs_pool
//! ```
//!
//! Override the warden binary path with `RVISOR_WARDEN_BIN=/path/to/rvisor-warden`.

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("warden_spawn_vs_pool benchmark currently supports Linux x86_64 only; skipping.");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    linux_x86_64::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_x86_64 {
    use std::fs;
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_kernel_abi::elf::{
        ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_X86_64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
    };
    use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
    use rvisor_protocol::{
        Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId,
        MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, SnapshotMode,
        SnapshotParts, SpawnMode, WardenControlMessage, WardenSnapshot, WardenStartColdBoot,
        WardenStartFromManifest, WardenStatus, WardenTerminate,
    };

    const PAGE_SIZE: usize = 4096;
    const WARMUP_TRIALS: usize = 2;
    const TRIALS: usize = 20;
    const IDLE_POOL_SAMPLES: usize = 10;

    const CLONE_WORKING_SET_PAGES: u64 = 1024; // 4 MiB
    const CLONE_SALT: u64 = 0xA55A_1234_5678_9ABC;
    const SNAPSHOT_WINDOW_MS: u64 = 400;
    const POLL_STEP_NS: u64 = 50_000; // 50 us nanosleep step inside CLOCK_REALTIME wait loop

    const CONNECT_POLL_INTERVAL: Duration = Duration::from_micros(100);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    const IO_TIMEOUT: Duration = Duration::from_secs(30);
    const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

    // -----------------------------------------------------------------------
    // TempDir & RAII Child Guards
    // -----------------------------------------------------------------------

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create unique temp dir");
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

    struct WardenProcess {
        child: Option<Child>,
        pid: u32,
        conn: UnixStream,
        sock_path: PathBuf,
        journal_path: PathBuf,
        stdout_path: Option<PathBuf>,
        stderr_path: PathBuf,
    }

    struct SpawnTimings {
        spawn_and_bind: Duration,
        handshake: Duration,
    }

    impl WardenProcess {
        fn spawn(
            bin: &Path,
            run_dir: &Path,
            name: &str,
            blob_dir: &Path,
            capture_stdout: bool,
            verify_idle: bool,
        ) -> (Self, SpawnTimings) {
            let sock_path = run_dir.join(format!("{name}.sock"));
            let journal_path = run_dir.join(format!("{name}.exit"));
            let stderr_path = run_dir.join(format!("{name}.err"));
            let stdout_path = if capture_stdout {
                Some(run_dir.join(format!("{name}.out")))
            } else {
                None
            };

            let t0 = Instant::now();
            let mut cmd = Command::new(bin);
            cmd.arg("--control-socket")
                .arg(&sock_path)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--exit-journal")
                .arg(&journal_path)
                .stdin(Stdio::null())
                .stderr(fs::File::create(&stderr_path).expect("create stderr file"));

            if let Some(ref out_path) = stdout_path {
                cmd.stdout(fs::File::create(out_path).expect("create stdout file"));
            } else {
                cmd.stdout(Stdio::null());
            }

            let mut child = cmd.spawn().expect("spawn rvisor-warden");
            let pid = child.id();

            let deadline = Instant::now() + CONNECT_TIMEOUT;
            let mut conn = loop {
                match UnixStream::connect(&sock_path) {
                    Ok(s) => break s,
                    Err(_) if Instant::now() < deadline => {
                        if let Ok(Some(status)) = child.try_wait() {
                            let err_txt = fs::read_to_string(&stderr_path).unwrap_or_default();
                            panic!(
                                "rvisor-warden ({name}) exited early with {status} before binding socket:\n{err_txt}"
                            );
                        }
                        thread::sleep(CONNECT_POLL_INTERVAL);
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let err_txt = fs::read_to_string(&stderr_path).unwrap_or_default();
                        panic!(
                            "rvisor-warden ({name}) did not bind {} within {:?}: {e}\nstderr:\n{err_txt}",
                            sock_path.display(),
                            CONNECT_TIMEOUT
                        );
                    }
                }
            };
            conn.set_read_timeout(Some(IO_TIMEOUT))
                .expect("set read timeout");
            conn.set_write_timeout(Some(IO_TIMEOUT))
                .expect("set write timeout");
            let spawn_and_bind = t0.elapsed();

            let t_hs = Instant::now();
            let hello = WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            };
            send_frame(&mut conn, &hello, 1);
            let (corr, reply) = recv_frame(&mut conn);
            assert_eq!(corr, 1, "Hello correlation mismatch");
            assert_eq!(
                reply,
                WardenControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                },
                "unexpected Hello reply"
            );
            let handshake = t_hs.elapsed();

            if verify_idle {
                send_frame(&mut conn, &WardenControlMessage::QueryStatus, 2);
                let (corr, reply) = recv_frame(&mut conn);
                assert_eq!(corr, 2, "QueryStatus correlation mismatch");
                assert_eq!(
                    reply,
                    WardenControlMessage::Status(WardenStatus::Idle),
                    "expected Idle status on pre-started warden"
                );
            }

            let proc = Self {
                child: Some(child),
                pid,
                conn,
                sock_path,
                journal_path,
                stdout_path,
                stderr_path,
            };
            (
                proc,
                SpawnTimings {
                    spawn_and_bind,
                    handshake,
                },
            )
        }

        fn send(&mut self, msg: &WardenControlMessage, corr: u64) {
            send_frame(&mut self.conn, msg, corr);
        }

        fn recv(&mut self) -> (u64, WardenControlMessage) {
            recv_frame(&mut self.conn)
        }

        fn try_recv(&mut self) -> Option<(u64, WardenControlMessage)> {
            try_recv_frame(&mut self.conn)
        }

        fn wait_stdout_contains(&self, needle: &str, timeout: Duration) {
            let out_path = self
                .stdout_path
                .as_ref()
                .expect("stdout capture not enabled");
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if fs::read_to_string(out_path).is_ok_and(|s| s.contains(needle)) {
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
            let out = fs::read_to_string(out_path).unwrap_or_default();
            let err = fs::read_to_string(&self.stderr_path).unwrap_or_default();
            panic!("timed out waiting for stdout {needle:?}; stdout={out:?}\nstderr:\n{err}");
        }

        fn wait_exit_clean(&mut self) {
            let mut child = match self.child.take() {
                Some(c) => c,
                None => return,
            };
            let deadline = Instant::now() + EXIT_TIMEOUT;
            let status = loop {
                if let Some(s) = child.try_wait().expect("try_wait warden") {
                    break s;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let err = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                    panic!(
                        "warden pid {} did not exit cleanly\nstderr:\n{err}",
                        self.pid
                    );
                }
                thread::sleep(Duration::from_millis(2));
            };
            if !status.success() {
                let err = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!("warden exited with {status}\nstderr:\n{err}");
            }
        }

        fn terminate_and_wait(&mut self, grace_ms: u32) {
            self.send(
                &WardenControlMessage::Terminate(WardenTerminate { grace_ms }),
                99,
            );
            while let Some((_, msg)) = self.try_recv() {
                if matches!(msg, WardenControlMessage::Exited(_)) {
                    break;
                }
            }
            self.wait_exit_clean();
        }
    }

    impl Drop for WardenProcess {
        fn drop(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = fs::remove_file(&self.sock_path);
            let _ = fs::remove_file(&self.journal_path);
            let _ = fs::remove_file(&self.stderr_path);
            if let Some(ref p) = self.stdout_path {
                let _ = fs::remove_file(p);
            }
        }
    }

    fn send_frame(conn: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
        let encoded = msg.encode_frame(corr).expect("encode warden frame");
        conn.write_all(&encoded).expect("write warden frame");
    }

    fn try_recv_frame(conn: &mut UnixStream) -> Option<(u64, WardenControlMessage)> {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        match conn.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return None,
            Err(e) => panic!("read warden frame header failed: {e}"),
        }
        let h = FrameHeader::decode(&hdr).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + h.payload_len as usize);
        full.extend_from_slice(&hdr);
        if h.payload_len > 0 {
            let mut payload = vec![0u8; h.payload_len as usize];
            conn.read_exact(&mut payload)
                .expect("read warden frame payload");
            full.extend_from_slice(&payload);
        }
        let (hdr, msg) = WardenControlMessage::decode_frame(&full).expect("decode warden frame");
        Some((hdr.correlation_id, msg))
    }

    fn recv_frame(conn: &mut UnixStream) -> (u64, WardenControlMessage) {
        try_recv_frame(conn).expect("warden closed control socket unexpectedly")
    }

    // -----------------------------------------------------------------------
    // Pure-Rust x86-64 Static ELF64 Builder (zero unsafe / external tools)
    // -----------------------------------------------------------------------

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

        fn jcc_rel32(&mut self, cc: u8, label: usize) {
            self.emit(&[0x0F, cc]);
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

        fn emit_exit_group(&mut self, code: u64) {
            self.mov_r64_imm64(0, 231); // SYS_exit_group
            self.mov_r64_imm64(7, code);
            self.syscall();
            self.emit(&[0x0F, 0x0B]); // ud2
        }

        fn emit_read_realtime_ns_to_rax(&mut self) {
            self.mov_r64_imm64(0, 228); // SYS_clock_gettime
            self.mov_r64_imm64(7, 0); // CLOCK_REALTIME
            self.emit(&[0x48, 0x89, 0xE6]); // mov rsi, rsp
            self.syscall();
            self.emit(&[0x48, 0x8B, 0x04, 0x24]); // mov rax, [rsp]
            self.mov_r64_imm64(2, 1_000_000_000);
            self.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx
            self.emit(&[0x48, 0x03, 0x44, 0x24, 0x08]); // add rax, [rsp + 8]
        }

        fn emit_realtime_deadline_ms(&mut self, wait_ms: u64) {
            self.emit(&[0x48, 0x83, 0xEC, 0x10]); // sub rsp, 16
            self.emit_read_realtime_ns_to_rax();
            self.mov_r64_imm64(2, wait_ms * 1_000_000);
            self.emit(&[0x48, 0x01, 0xD0]); // add rax, rdx
            self.emit(&[0x49, 0x89, 0xC5]); // mov r13, rax
            self.emit(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16
        }

        fn emit_realtime_wait_until_r13(&mut self, step_ns: u64) {
            self.emit(&[0x48, 0x83, 0xEC, 0x20]); // sub rsp, 32
            self.mov_r64_imm64(0, 0);
            self.emit(&[0x48, 0x89, 0x44, 0x24, 0x10]); // [rsp+16] = tv_sec (0)
            self.mov_r64_imm64(0, step_ns);
            self.emit(&[0x48, 0x89, 0x44, 0x24, 0x18]); // [rsp+24] = tv_nsec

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

        fn emit_mmap_anon_to_r12(&mut self, num_pages: u64, fail_lbl: usize) {
            self.mov_r64_imm64(0, 9); // SYS_mmap
            self.mov_r64_imm64(7, 0); // addr = NULL
            self.mov_r64_imm64(6, num_pages * (PAGE_SIZE as u64)); // len
            self.mov_r64_imm64(2, 3); // PROT_READ | PROT_WRITE
            self.mov_r64_imm64(10, 0x22); // MAP_PRIVATE | MAP_ANONYMOUS
            self.mov_r64_imm64(8, u64::MAX); // fd = -1
            self.mov_r64_imm64(9, 0); // offset = 0
            self.syscall();
            self.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
            self.jcc_rel32(0x88, fail_lbl); // js fail
            self.emit(&[0x49, 0x89, 0xC4]); // mov r12, rax
        }

        fn emit_touch_pages_stride(&mut self, num_pages: u64, salt: u64) {
            let end_byte = num_pages * (PAGE_SIZE as u64);
            self.mov_r64_imm64(1, 0); // rcx = 0
            self.mov_r64_imm64(2, end_byte); // rdx = end
            self.mov_r64_imm64(6, salt); // rsi = salt
            let loop_lbl = self.new_label();
            let done_lbl = self.new_label();
            self.bind_label(loop_lbl);
            self.emit(&[0x48, 0x39, 0xD1]); // cmp rcx, rdx
            self.jcc_rel32(0x83, done_lbl); // jae done
            self.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
            self.emit(&[0x48, 0x31, 0xC8]); // xor rax, rcx
            self.emit(&[0x49, 0x89, 0x04, 0x0C]); // mov [r12 + rcx], rax
            self.emit(&[0x48, 0x81, 0xC1]); // add rcx, 4096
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
                let disp =
                    i32::try_from((rodata_start + rodata_off) as i64 - (patch_at + 4) as i64)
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
            elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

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
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());

            let code_end = CODE_OFFSET + self.code.len();
            elf[CODE_OFFSET..code_end].copy_from_slice(&self.code);
            elf[code_end..code_end + self.rodata.len()].copy_from_slice(&self.rodata);
            elf
        }
    }

    /// Tiny static x86-64 guest: writes 1 byte ("!") to stdout and exits 0.
    fn build_tiny_exit_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        a.emit_write_stdout(b"!");
        a.emit_exit_group(0);
        a.build_elf64()
    }

    /// 4 MiB static x86-64 guest for live snapshot + clone restore:
    /// 1. `mmap` 4 MiB (1024 pages) and write non-zero salt to every page.
    /// 2. Compute `CLOCK_REALTIME + SNAPSHOT_WINDOW_MS`, print `"R\n"`.
    /// 3. Wait in `50 us` `nanosleep` steps until wall-clock passes the deadline.
    /// 4. Verify page 0 canary matches `CLONE_SALT` and call `exit_group(0)`.
    fn build_4mib_clone_elf() -> Vec<u8> {
        let mut a = X86Asm::new();
        let fail_lbl = a.new_label();

        a.emit_mmap_anon_to_r12(CLONE_WORKING_SET_PAGES, fail_lbl);
        a.emit_touch_pages_stride(CLONE_WORKING_SET_PAGES, CLONE_SALT);
        a.emit_realtime_deadline_ms(SNAPSHOT_WINDOW_MS);
        a.emit_write_stdout(b"R\n");
        a.emit_realtime_wait_until_r13(POLL_STEP_NS);

        // Verify page 0 canary is intact after clone restore (faults page 0).
        a.mov_r64_imm64(0, CLONE_SALT); // rax = CLONE_SALT
        a.emit(&[0x49, 0x39, 0x04, 0x24]); // cmp [r12], rax
        a.jcc_rel32(0x85, fail_lbl); // jne fail
        a.emit_exit_group(0);

        a.bind_label(fail_lbl);
        a.emit_exit_group(99);
        a.build_elf64()
    }

    // -----------------------------------------------------------------------
    // Binary discovery & /proc/<pid>/smaps_rollup parsing
    // -----------------------------------------------------------------------

    fn locate_warden_bin() -> PathBuf {
        if let Some(p) = std::env::var_os("RVISOR_WARDEN_BIN") {
            let path = PathBuf::from(p);
            if path.is_file() {
                return path;
            }
            eprintln!(
                "ERROR: RVISOR_WARDEN_BIN points to missing file: {}",
                path.display()
            );
            std::process::exit(1);
        }

        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root")
            .to_path_buf();
        let release_bin = workspace_root.join("target/release/rvisor-warden");
        if release_bin.is_file() {
            return release_bin;
        }

        eprintln!(
            "ERROR: rvisor-warden release binary not found at {}.\n\
             Build it first with:\n  \
             cargo build --release --bin rvisor-warden && cargo bench -p rvisor-warden --bench warden_spawn_vs_pool\n\
             Or set RVISOR_WARDEN_BIN=/path/to/rvisor-warden.",
            release_bin.display()
        );
        std::process::exit(1);
    }

    #[derive(Clone, Copy, Debug)]
    struct SmapsRollup {
        rss_kib: u64,
        pss_kib: u64,
        pss_anon_kib: u64,
        private_dirty_kib: u64,
    }

    fn read_smaps_rollup(pid: u32) -> SmapsRollup {
        let path = format!("/proc/{pid}/smaps_rollup");
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let mut rss_kib = None;
        let mut pss_kib = None;
        let mut pss_anon_kib = None;
        let mut private_dirty_kib = None;

        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(key) = parts.next() else { continue };
            let Some(val_str) = parts.next() else {
                continue;
            };
            let Ok(val) = val_str.parse::<u64>() else {
                continue;
            };
            match key {
                "Rss:" => rss_kib = Some(val),
                "Pss:" => pss_kib = Some(val),
                "Pss_Anon:" => pss_anon_kib = Some(val),
                "Private_Dirty:" => private_dirty_kib = Some(val),
                _ => {}
            }
        }

        SmapsRollup {
            rss_kib: rss_kib.expect("Rss in smaps_rollup"),
            pss_kib: pss_kib.expect("Pss in smaps_rollup"),
            pss_anon_kib: pss_anon_kib.unwrap_or(0),
            private_dirty_kib: private_dirty_kib.expect("Private_Dirty in smaps_rollup"),
        }
    }

    // -----------------------------------------------------------------------
    // Stats helpers
    // -----------------------------------------------------------------------

    struct Stats {
        p50_ms: f64,
        min_ms: f64,
        p95_ms: f64,
        max_ms: f64,
    }

    fn summarize(samples: &[Duration]) -> Stats {
        assert!(!samples.is_empty());
        let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1_000.0).collect();
        ms.sort_by(f64::total_cmp);
        let n = ms.len();
        let p50_ms = if n.is_multiple_of(2) {
            (ms[n / 2 - 1] + ms[n / 2]) * 0.5
        } else {
            ms[n / 2]
        };
        let p95_idx = ((n as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        Stats {
            p50_ms,
            min_ms: ms[0],
            p95_ms: ms[p95_idx],
            max_ms: ms[n - 1],
        }
    }

    fn summarize_u64(samples: &[u64]) -> (f64, u64, u64) {
        assert!(!samples.is_empty());
        let mut v = samples.to_vec();
        v.sort_unstable();
        let n = v.len();
        let p50 = if n.is_multiple_of(2) {
            (v[n / 2 - 1] as f64 + v[n / 2] as f64) * 0.5
        } else {
            v[n / 2] as f64
        };
        (p50, v[0], v[n - 1])
    }

    // -----------------------------------------------------------------------
    // Trial runners
    // -----------------------------------------------------------------------

    #[derive(Clone, Copy)]
    struct FreshTrial {
        spawn_and_bind: Duration,
        handshake: Duration,
        start_to_ready: Duration,
        total_to_ready: Duration,
        total_to_exited: Duration,
    }

    #[derive(Clone, Copy)]
    struct PoolTrial {
        start_to_ready: Duration,
        total_to_exited: Duration,
    }

    fn drive_start_to_exit(
        warden: &mut WardenProcess,
        start_msg: &WardenControlMessage,
        corr: u64,
    ) -> (Duration, Duration, ExitRecord) {
        let t_start = Instant::now();
        warden.send(start_msg, corr);

        let (c, reply) = warden.recv();
        assert_eq!(c, corr, "Start correlation mismatch");
        assert_eq!(reply, WardenControlMessage::Ready, "expected Ready");
        let start_to_ready = t_start.elapsed();

        let rec = loop {
            match warden.recv() {
                (_, WardenControlMessage::GuestReady) => continue,
                (_, WardenControlMessage::Exited(rec)) => break rec,
                other => panic!("unexpected message waiting for Exited: {other:?}"),
            }
        };
        let start_to_exited = t_start.elapsed();
        assert_eq!(
            (rec.reason, rec.exit_code),
            (ExitReason::Exited, 0),
            "guest did not exit cleanly: {rec:?}"
        );
        (start_to_ready, start_to_exited, rec)
    }

    fn run_fresh_trial(
        bin: &Path,
        run_dir: &Path,
        name: &str,
        blob_dir: &Path,
        start_msg: &WardenControlMessage,
    ) -> FreshTrial {
        let t0 = Instant::now();
        let (mut warden, timings) =
            WardenProcess::spawn(bin, run_dir, name, blob_dir, false, false);
        let (start_to_ready, _start_to_exited, _) = drive_start_to_exit(&mut warden, start_msg, 10);
        let total_to_exited = t0.elapsed();
        let total_to_ready = timings.spawn_and_bind + timings.handshake + start_to_ready;
        warden.wait_exit_clean();
        FreshTrial {
            spawn_and_bind: timings.spawn_and_bind,
            handshake: timings.handshake,
            start_to_ready,
            total_to_ready,
            total_to_exited,
        }
    }

    fn run_pool_trial(
        bin: &Path,
        run_dir: &Path,
        name: &str,
        blob_dir: &Path,
        start_msg: &WardenControlMessage,
    ) -> PoolTrial {
        // Pre-start the warden outside the timed window: process spawned,
        // socket bound, Hello/HelloAck negotiated, QueryStatus == Idle verified.
        let (mut warden, _timings) =
            WardenProcess::spawn(bin, run_dir, name, blob_dir, false, true);

        let (start_to_ready, total_to_exited, _) = drive_start_to_exit(&mut warden, start_msg, 10);
        warden.wait_exit_clean();
        PoolTrial {
            start_to_ready,
            total_to_exited,
        }
    }

    fn create_4mib_clone_manifest(bin: &Path, run_dir: &Path, blob_dir: &Path) -> (BlobId, u64) {
        let store = LocalDirStore::open(blob_dir).expect("open blob dir");
        let elf = build_4mib_clone_elf();
        let (image, _) = store.put_data(&elf).expect("put 4 MiB guest ELF");
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["clone4m".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .expect("put 4 MiB cold boot spec");

        let (mut tmpl, _) = WardenProcess::spawn(bin, run_dir, "template-4m", blob_dir, true, true);

        let template_started = Instant::now();
        let job_id = JobId::new(1, 1);
        let epoch = PlacementEpoch(1);
        tmpl.send(
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch,
                spec_blob,
                lease_deadline_ms: 60_000,
            }),
            10,
        );
        assert_eq!(tmpl.recv(), (10, WardenControlMessage::Ready));
        tmpl.wait_stdout_contains("R\n", Duration::from_secs(10));

        tmpl.send(
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch,
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            11,
        );
        let (manifest, bytes_written) = match tmpl.recv() {
            (11, WardenControlMessage::SnapshotCommitted(done)) => {
                assert_eq!(done.captured_parts, SnapshotParts::FS_AND_MEMORY);
                assert!(
                    done.bytes_written >= (CLONE_WORKING_SET_PAGES * PAGE_SIZE as u64),
                    "expected >= 4 MiB snapshot, got {} bytes",
                    done.bytes_written
                );
                (done.manifest, done.bytes_written)
            }
            other => panic!("expected SnapshotCommitted, got {other:?}"),
        };

        tmpl.terminate_and_wait(0);
        drop(tmpl);

        // Wait until the guest's CLOCK_REALTIME deadline has elapsed so every
        // subsequent clone exits immediately after restore.
        let target_elapsed = Duration::from_millis(SNAPSHOT_WINDOW_MS + 60);
        if let Some(rem) = target_elapsed.checked_sub(template_started.elapsed()) {
            thread::sleep(rem);
        }

        (manifest, bytes_written)
    }

    fn print_scenario_report(title: &str, fresh: &[FreshTrial], pool: &[PoolTrial]) {
        let f_spawn = summarize(&fresh.iter().map(|t| t.spawn_and_bind).collect::<Vec<_>>());
        let f_hs = summarize(&fresh.iter().map(|t| t.handshake).collect::<Vec<_>>());
        let f_s2r = summarize(&fresh.iter().map(|t| t.start_to_ready).collect::<Vec<_>>());
        let f_ready = summarize(&fresh.iter().map(|t| t.total_to_ready).collect::<Vec<_>>());
        let f_exit = summarize(&fresh.iter().map(|t| t.total_to_exited).collect::<Vec<_>>());

        let p_ready = summarize(&pool.iter().map(|t| t.start_to_ready).collect::<Vec<_>>());
        let p_exit = summarize(&pool.iter().map(|t| t.total_to_exited).collect::<Vec<_>>());

        let saved_ready_ms = f_ready.p50_ms - p_ready.p50_ms;
        let saved_ready_pct = (saved_ready_ms / f_ready.p50_ms) * 100.0;
        let saved_exit_ms = f_exit.p50_ms - p_exit.p50_ms;
        let saved_exit_pct = (saved_exit_ms / f_exit.p50_ms) * 100.0;

        println!("\n=== {title} ({TRIALS} interleaved trials/mode) ===");
        println!("| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |");
        println!("|---|---:|---:|---:|---:|");
        println!(
            "| Fresh: total request -> Ready | {:.3} | {:.3} | {:.3} | {:.3} |",
            f_ready.p50_ms, f_ready.min_ms, f_ready.p95_ms, f_ready.max_ms
        );
        println!(
            "|   (a) spawn + socket bind | {:.3} | {:.3} | {:.3} | {:.3} |",
            f_spawn.p50_ms, f_spawn.min_ms, f_spawn.p95_ms, f_spawn.max_ms
        );
        println!(
            "|   (b) wire Hello handshake | {:.3} | {:.3} | {:.3} | {:.3} |",
            f_hs.p50_ms, f_hs.min_ms, f_hs.p95_ms, f_hs.max_ms
        );
        println!(
            "|   (c) Start -> Ready | {:.3} | {:.3} | {:.3} | {:.3} |",
            f_s2r.p50_ms, f_s2r.min_ms, f_s2r.p95_ms, f_s2r.max_ms
        );
        println!(
            "| Pooled (idle): Start -> Ready | {:.3} | {:.3} | {:.3} | {:.3} |",
            p_ready.p50_ms, p_ready.min_ms, p_ready.p95_ms, p_ready.max_ms
        );
        println!(
            "| Fresh: total request -> Exited | {:.3} | {:.3} | {:.3} | {:.3} |",
            f_exit.p50_ms, f_exit.min_ms, f_exit.p95_ms, f_exit.max_ms
        );
        println!(
            "| Pooled (idle): Start -> Exited | {:.3} | {:.3} | {:.3} | {:.3} |",
            p_exit.p50_ms, p_exit.min_ms, p_exit.p95_ms, p_exit.max_ms
        );
        println!(
            "Delta (Fresh - Pooled) at p50: Ready = {saved_ready_ms:+.3} ms ({saved_ready_pct:+.1}%), \
             Exited = {saved_exit_ms:+.3} ms ({saved_exit_pct:+.1}%)"
        );
    }

    pub fn run() {
        let bin = locate_warden_bin();
        let platform_env =
            std::env::var("RVISOR_PLATFORM").unwrap_or_else(|_| "auto (default)".into());
        let tmp = TempDir::new("rvisor-warden-pool-bench");
        let blob_dir = tmp.path().join("blobs");
        fs::create_dir_all(&blob_dir).expect("create blob dir");

        println!("=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===");
        let bin_label = bin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rvisor-warden".into());
        println!(
            "binary={bin_label}  platform={platform_env}  trials={TRIALS}  warmup={WARMUP_TRIALS}  connect_poll={}us",
            CONNECT_POLL_INTERVAL.as_micros()
        );

        // -------------------------------------------------------------------
        // Scenario A: Cold boot (tiny static ELF: write 1 byte + exit_group 0)
        // -------------------------------------------------------------------
        let cold_spec_blob = {
            let store = LocalDirStore::open(&blob_dir).expect("open blob dir");
            let elf = build_tiny_exit_elf();
            let (image, _) = store.put_data(&elf).expect("put tiny exit ELF");
            let (spec, _) = store
                .put_cold_boot_spec(&ColdBootSpec {
                    image,
                    argv: vec!["tiny".into()],
                    env: vec![],
                    tty: false,
                    options: Default::default(),
                })
                .expect("put cold boot spec");
            spec
        };

        let make_cold_msg = |seq: u64| {
            WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(100, seq),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: cold_spec_blob,
                lease_deadline_ms: 60_000,
            })
        };

        for w in 0..WARMUP_TRIALS {
            let _ = run_fresh_trial(
                &bin,
                tmp.path(),
                &format!("cold-warmup-f-{w}"),
                &blob_dir,
                &make_cold_msg(w as u64 + 1),
            );
            let _ = run_pool_trial(
                &bin,
                tmp.path(),
                &format!("cold-warmup-p-{w}"),
                &blob_dir,
                &make_cold_msg(w as u64 + 100),
            );
        }

        let mut cold_fresh = Vec::with_capacity(TRIALS);
        let mut cold_pool = Vec::with_capacity(TRIALS);
        for i in 0..TRIALS {
            let msg_f = make_cold_msg(1000 + i as u64 * 2);
            let msg_p = make_cold_msg(1001 + i as u64 * 2);
            if i.is_multiple_of(2) {
                cold_fresh.push(run_fresh_trial(
                    &bin,
                    tmp.path(),
                    &format!("cold-f-{i}"),
                    &blob_dir,
                    &msg_f,
                ));
                cold_pool.push(run_pool_trial(
                    &bin,
                    tmp.path(),
                    &format!("cold-p-{i}"),
                    &blob_dir,
                    &msg_p,
                ));
            } else {
                cold_pool.push(run_pool_trial(
                    &bin,
                    tmp.path(),
                    &format!("cold-p-{i}"),
                    &blob_dir,
                    &msg_p,
                ));
                cold_fresh.push(run_fresh_trial(
                    &bin,
                    tmp.path(),
                    &format!("cold-f-{i}"),
                    &blob_dir,
                    &msg_f,
                ));
            }
        }
        print_scenario_report(
            "Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited)",
            &cold_fresh,
            &cold_pool,
        );

        // -------------------------------------------------------------------
        // Scenario B: Clone restore (4 MiB live snapshot -> StartFromManifest(Clone))
        // -------------------------------------------------------------------
        let (manifest, bytes_written) = create_4mib_clone_manifest(&bin, tmp.path(), &blob_dir);
        println!(
            "\nScenario B template snapshot committed: bytes_written={} ({:.2} MiB)",
            bytes_written,
            bytes_written as f64 / (1024.0 * 1024.0)
        );

        let make_clone_msg = |seq: u64| {
            WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id: JobId::new(200, seq),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(2),
                manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Clone,
                lease_deadline_ms: 60_000,
            })
        };

        for w in 0..WARMUP_TRIALS {
            let _ = run_fresh_trial(
                &bin,
                tmp.path(),
                &format!("clone-warmup-f-{w}"),
                &blob_dir,
                &make_clone_msg(w as u64 + 1),
            );
            let _ = run_pool_trial(
                &bin,
                tmp.path(),
                &format!("clone-warmup-p-{w}"),
                &blob_dir,
                &make_clone_msg(w as u64 + 100),
            );
        }

        let mut clone_fresh = Vec::with_capacity(TRIALS);
        let mut clone_pool = Vec::with_capacity(TRIALS);
        for i in 0..TRIALS {
            let msg_f = make_clone_msg(2000 + i as u64 * 2);
            let msg_p = make_clone_msg(2001 + i as u64 * 2);
            if i.is_multiple_of(2) {
                clone_fresh.push(run_fresh_trial(
                    &bin,
                    tmp.path(),
                    &format!("clone-f-{i}"),
                    &blob_dir,
                    &msg_f,
                ));
                clone_pool.push(run_pool_trial(
                    &bin,
                    tmp.path(),
                    &format!("clone-p-{i}"),
                    &blob_dir,
                    &msg_p,
                ));
            } else {
                clone_pool.push(run_pool_trial(
                    &bin,
                    tmp.path(),
                    &format!("clone-p-{i}"),
                    &blob_dir,
                    &msg_p,
                ));
                clone_fresh.push(run_fresh_trial(
                    &bin,
                    tmp.path(),
                    &format!("clone-f-{i}"),
                    &blob_dir,
                    &msg_f,
                ));
            }
        }
        print_scenario_report(
            "Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited)",
            &clone_fresh,
            &clone_pool,
        );

        // -------------------------------------------------------------------
        // Scenario C: Idle pool memory cost (10 simultaneously idle wardens)
        // -------------------------------------------------------------------
        let mut idle_pool = Vec::with_capacity(IDLE_POOL_SAMPLES);
        for i in 0..IDLE_POOL_SAMPLES {
            let (w, _) = WardenProcess::spawn(
                &bin,
                tmp.path(),
                &format!("idle-mem-{i}"),
                &blob_dir,
                false,
                true,
            );
            idle_pool.push(w);
        }
        // Let idle wardens settle into their recv_command_timeout loop.
        thread::sleep(Duration::from_millis(50));

        let rollups: Vec<SmapsRollup> =
            idle_pool.iter().map(|w| read_smaps_rollup(w.pid)).collect();

        for w in &mut idle_pool {
            w.terminate_and_wait(0);
        }
        drop(idle_pool);

        let rss: Vec<u64> = rollups.iter().map(|r| r.rss_kib).collect();
        let pss: Vec<u64> = rollups.iter().map(|r| r.pss_kib).collect();
        let pss_anon: Vec<u64> = rollups.iter().map(|r| r.pss_anon_kib).collect();
        let priv_dirty: Vec<u64> = rollups.iter().map(|r| r.private_dirty_kib).collect();

        let (rss_p50, rss_min, rss_max) = summarize_u64(&rss);
        let (pss_p50, pss_min, pss_max) = summarize_u64(&pss);
        let (anon_p50, anon_min, anon_max) = summarize_u64(&pss_anon);
        let (pd_p50, pd_min, pd_max) = summarize_u64(&priv_dirty);

        let pss_sum_kib: u64 = pss.iter().sum();
        let pd_sum_kib: u64 = priv_dirty.iter().sum();

        println!(
            "\n=== Scenario C: Idle Pool Memory ({IDLE_POOL_SAMPLES} simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ==="
        );
        println!("| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |");
        println!("|---|---:|---:|---:|");
        println!(
            "| Rss | {:.1} | {}..{} | {:.2} (non-additive) |",
            rss_p50,
            rss_min,
            rss_max,
            rss.iter().sum::<u64>() as f64 / 1024.0
        );
        println!(
            "| Pss | {:.1} | {}..{} | {:.2} |",
            pss_p50,
            pss_min,
            pss_max,
            pss_sum_kib as f64 / 1024.0
        );
        println!(
            "| Pss_Anon | {:.1} | {}..{} | {:.2} |",
            anon_p50,
            anon_min,
            anon_max,
            pss_anon.iter().sum::<u64>() as f64 / 1024.0
        );
        println!(
            "| Private_Dirty | {:.1} | {}..{} | {:.2} |",
            pd_p50,
            pd_min,
            pd_max,
            pd_sum_kib as f64 / 1024.0
        );
    }
}
