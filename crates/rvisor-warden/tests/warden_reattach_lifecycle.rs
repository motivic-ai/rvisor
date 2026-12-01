#![forbid(unsafe_code)]

//! End-to-end process tests for `rvisor-warden` lifecycle hardening (Phase 2 Step 3A):
//! - Monotonic `vN` binary version banner (`--version` / `-V` -> `rvisor-warden v1`).
//! - Deterministic per-job host run directory (`--job-dir <run_root>/jobs/<shard>-<seq>`).
//! - Worker live-upgrade / crash-recovery control-socket reattach survival (`Active ->
//!   Upgrading -> Active`, U5): Worker A boots a real guest and disconnects -> guest keeps
//!   running -> Worker B reconnects fresh -> `Status(Running)` -> `RenewLease` -> `Terminate`
//!   -> `Exited` + atomic `exit.journal`.
//! - Guest exit while zero workers are connected still writes an atomic `exit.journal`.

use std::process::Command;

use rvisor_warden_control::WARDEN_BINARY_VERSION_TAG;

#[test]
fn cli_version_prints_exact_monotonic_vn_banner() {
    let bin = env!("CARGO_BIN_EXE_rvisor-warden");
    for flag in ["--version", "-V"] {
        let out = Command::new(bin)
            .arg(flag)
            .output()
            .expect("run rvisor-warden --version");
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            format!("rvisor-warden {WARDEN_BINARY_VERSION_TAG}"),
            "unexpected {flag} output"
        );
        assert_eq!(stdout.trim(), "rvisor-warden v1");
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_e2e {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_image::{ImageConfig, IngestOptions, ingest_single_binary};
    #[cfg(target_arch = "aarch64")]
    use rvisor_kernel_abi::elf::EM_AARCH64;
    #[cfg(target_arch = "x86_64")]
    use rvisor_kernel_abi::elf::EM_X86_64;
    use rvisor_kernel_abi::elf::{
        ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
    };
    use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
    use rvisor_kernel_frames::PAGE_SIZE;
    use rvisor_protocol::{
        Attempt, ExitReason, FrameHeader, JobId, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
        PlacementEpoch, WardenControlMessage, WardenStartColdBoot, WardenStatus, WardenTerminate,
    };
    use rvisor_warden_control::{ExitJournal, WardenJobDir};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn spawn(cmd: &mut Command) -> Self {
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn rvisor-warden");
            Self(Some(child))
        }

        fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
            let child = self.0.as_mut()?;
            if let Ok(Some(status)) = child.try_wait() {
                let _ = self.0.take();
                return Some(status);
            }
            None
        }

        fn wait_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Some(status) = self.try_wait() {
                    return Some(status);
                }
                thread::sleep(Duration::from_millis(15));
            }
            None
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

    fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(sock) {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    return s;
                }
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                Err(e) => panic!(
                    "rvisor-warden did not bind control socket {} within {:?}: {e}",
                    sock.display(),
                    timeout
                ),
            }
        }
    }

    fn send_frame(stream: &mut UnixStream, version: u16, corr_id: u64, msg: &WardenControlMessage) {
        let bytes = msg
            .encode_frame_with_version(version, corr_id)
            .expect("encode frame");
        stream.write_all(&bytes).expect("write frame");
    }

    fn read_frame(stream: &mut UnixStream) -> (FrameHeader, WardenControlMessage) {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read frame header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        if hdr.payload_len > 0 {
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read frame payload");
            full.extend_from_slice(&payload);
        }
        WardenControlMessage::decode_frame(&full).expect("decode warden frame")
    }

    /// Build a minimal static native-arch ELF64 binary with the given machine code.
    fn wrap_static_elf(machine: u16, code: &[u8]) -> Vec<u8> {
        let page_u64 = PAGE_SIZE as u64;
        let page_base: u64 = 0x40_0000;
        let code_off = ELF64_EHDR_SIZE + ELF64_PHDR_SIZE;
        let entry_vaddr = page_base + code_off as u64;
        let total_len = code_off + code.len();
        let mut img = vec![0u8; total_len];

        let mut e_ident = [0u8; 16];
        e_ident[0..4].copy_from_slice(&ELF_MAGIC);
        e_ident[4] = ELFCLASS64;
        e_ident[5] = ELFDATA2LSB;
        e_ident[6] = EV_CURRENT;

        let ehdr = Elf64Ehdr {
            e_ident,
            e_type: ET_EXEC,
            e_machine: machine,
            e_version: u32::from(EV_CURRENT),
            e_entry: entry_vaddr,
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
        img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

        let phdr = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R | PF_X,
            p_offset: 0,
            p_vaddr: page_base,
            p_paddr: page_base,
            p_filesz: total_len as u64,
            p_memsz: total_len as u64,
            p_align: page_u64,
        };
        img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
        img[code_off..total_len].copy_from_slice(code);
        img
    }

    /// Build a native Linux ELF64 that sleeps via `nanosleep` in a loop until terminated.
    #[cfg(target_arch = "x86_64")]
    fn build_sleeper_elf() -> Vec<u8> {
        // sub rsp, 16
        // mov qword [rsp], 30
        // mov qword [rsp+8], 0
        // .loop:
        //   mov rdi, rsp
        //   xor esi, esi
        //   mov eax, 35 (SYS_nanosleep)
        //   syscall
        //   jmp .loop (-14)
        let code: &[u8] = &[
            0x48, 0x83, 0xec, 0x10, // sub rsp, 16
            0x48, 0xc7, 0x04, 0x24, 30, 0, 0, 0, // mov qword [rsp], 30
            0x48, 0xc7, 0x44, 0x24, 0x08, 0, 0, 0, 0, // mov qword [rsp+8], 0
            0x48, 0x89, 0xe7, // mov rdi, rsp
            0x31, 0xf6, // xor esi, esi
            0xb8, 35, 0, 0, 0, // mov eax, 35
            0x0f, 0x05, // syscall
            0xeb, 0xf2, // jmp -14
        ];
        wrap_static_elf(EM_X86_64, code)
    }

    #[cfg(target_arch = "aarch64")]
    fn build_sleeper_elf() -> Vec<u8> {
        let insns: [u32; 10] = [
            0xd100_43ff, // sub sp, sp, #16
            0xd280_03c0, // movz x0, #30
            0xf900_03e0, // str x0, [sp]
            0xd280_0001, // movz x1, #0
            0xf900_07e1, // str x1, [sp, #8]
            0x9100_03e0, // mov x0, sp
            0xd280_0001, // movz x1, #0
            0xd280_0ca8, // movz x8, #101 (SYS_nanosleep)
            0xd400_0001, // svc #0
            0x17ff_fffc, // b -4 insns
        ];
        let mut code = Vec::with_capacity(insns.len() * 4);
        for insn in insns {
            code.extend_from_slice(&insn.to_le_bytes());
        }
        wrap_static_elf(EM_AARCH64, &code)
    }

    /// Build a native Linux ELF64 that sleeps `delay_ns` nanoseconds then calls `exit_group(code)`.
    #[cfg(target_arch = "x86_64")]
    fn build_delayed_exit_elf(delay_ns: u32, exit_code: u32) -> Vec<u8> {
        let ns = delay_ns.to_le_bytes();
        let ec = exit_code.to_le_bytes();
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x83, 0xec, 0x10]); // sub rsp, 16
        code.extend_from_slice(&[0x48, 0xc7, 0x04, 0x24, 0, 0, 0, 0]); // mov qword [rsp], 0
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x08]); // mov qword [rsp+8], delay_ns
        code.extend_from_slice(&ns);
        code.extend_from_slice(&[0x48, 0x89, 0xe7]); // mov rdi, rsp
        code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi
        code.extend_from_slice(&[0xb8, 35, 0, 0, 0]); // mov eax, 35 (SYS_nanosleep)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        code.push(0xbf); // mov edi, exit_code
        code.extend_from_slice(&ec);
        code.extend_from_slice(&[0xb8, 231, 0, 0, 0]); // mov eax, 231 (SYS_exit_group)
        code.extend_from_slice(&[0x0f, 0x05]); // syscall
        wrap_static_elf(EM_X86_64, &code)
    }

    #[cfg(target_arch = "aarch64")]
    fn build_delayed_exit_elf(delay_ns: u32, exit_code: u32) -> Vec<u8> {
        let hi = (delay_ns >> 16) & 0xffff;
        let lo = delay_ns & 0xffff;
        let insns: [u32; 13] = [
            0xd100_43ff,                               // sub sp, sp, #16
            0xd280_0000,                               // movz x0, #0
            0xf900_03e0,                               // str x0, [sp]
            0xd2a0_0001 | (hi << 5),                   // movz x1, #hi, lsl #16
            0xf280_0001 | (lo << 5),                   // movk x1, #lo
            0xf900_07e1,                               // str x1, [sp, #8]
            0x9100_03e0,                               // mov x0, sp
            0xd280_0001,                               // movz x1, #0
            0xd280_0ca8,                               // movz x8, #101 (SYS_nanosleep)
            0xd400_0001,                               // svc #0
            0xd280_0000 | ((exit_code & 0xffff) << 5), // movz x0, #exit_code
            0xd280_0bc8,                               // movz x8, #94 (SYS_exit_group)
            0xd400_0001,                               // svc #0
        ];
        let mut code = Vec::with_capacity(insns.len() * 4);
        for insn in insns {
            code.extend_from_slice(&insn.to_le_bytes());
        }
        wrap_static_elf(EM_AARCH64, &code)
    }

    fn ingest_guest_spec(blob_dir: &Path, elf_bytes: &[u8]) -> BlobId {
        let store = LocalDirStore::open(blob_dir).expect("open blob store");
        let cfg = ImageConfig {
            entrypoint: vec!["/bin/guest".into()],
            cmd: Vec::new(),
            env: Vec::new(),
            working_dir: "/".into(),
            user: "0:0".into(),
        };
        let ingested = ingest_single_binary(
            &store,
            "/bin/guest",
            elf_bytes,
            cfg,
            &IngestOptions::default(),
        )
        .expect("ingest guest binary");
        let spec = ColdBootSpec {
            image: ingested.image_id,
            argv: vec!["/bin/guest".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        };
        let (spec_id, _) = store.put_cold_boot_spec(&spec).expect("put ColdBootSpec");
        spec_id
    }

    #[test]
    fn e2e_job_dir_reattach_survives_worker_disconnect_renews_lease_and_terminates() {
        let tmp = TempDir::new("rvisor-warden-e2e-reattach");
        let blob_dir = tmp.0.join("blobs");
        fs::create_dir_all(&blob_dir).unwrap();

        let job_id = JobId::new(0x0007, 0x0000_0000_0000_0042);
        let layout = WardenJobDir::for_job(&tmp.0, job_id);
        // Intentionally do NOT pre-create `layout.job_dir()` so we verify `--job-dir` creates it.
        assert!(!layout.job_dir().exists());

        let spec_blob = ingest_guest_spec(&blob_dir, &build_sleeper_elf());

        let bin = env!("CARGO_BIN_EXE_rvisor-warden");
        let mut cmd = Command::new(bin);
        cmd.arg("--job-dir")
            .arg(layout.job_dir())
            .arg("--blob-dir")
            .arg(&blob_dir);
        let mut child = ChildGuard::spawn(&mut cmd);

        // Worker A connects to `<job_dir>/warden.sock`, handshakes, boots the real guest, gets Ready.
        let mut worker_a =
            connect_with_retry(&layout.control_socket_path(), Duration::from_secs(5));
        assert!(layout.job_dir().is_dir());

        send_frame(
            &mut worker_a,
            PROTOCOL_VERSION,
            1,
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = read_frame(&mut worker_a);
        assert_eq!(hdr.correlation_id, 1);
        assert_eq!(
            msg,
            WardenControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        );

        send_frame(
            &mut worker_a,
            PROTOCOL_VERSION,
            2,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 11,
                attempt: Attempt(1),
                epoch: PlacementEpoch(5),
                spec_blob,
                lease_deadline_ms: 5_000,
            }),
        );
        let (hdr, msg) = read_frame(&mut worker_a);
        assert_eq!(hdr.correlation_id, 2);
        assert_eq!(msg, WardenControlMessage::Ready);

        // Worker A drops its Unix socket connection (simulating worker crash or live upgrade).
        drop(worker_a);
        thread::sleep(Duration::from_millis(80));
        assert!(
            child.try_wait().is_none(),
            "warden must stay alive and keep running guest after Worker A disconnects"
        );

        // Worker B connects fresh to `<job_dir>/warden.sock`, handshakes, queries Status, renews lease.
        let mut worker_b =
            connect_with_retry(&layout.control_socket_path(), Duration::from_secs(5));
        send_frame(
            &mut worker_b,
            PROTOCOL_VERSION,
            10,
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = read_frame(&mut worker_b);
        assert_eq!(hdr.correlation_id, 10);
        assert_eq!(
            msg,
            WardenControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        );

        send_frame(
            &mut worker_b,
            PROTOCOL_VERSION,
            11,
            &WardenControlMessage::QueryStatus,
        );
        let (hdr, msg) = read_frame(&mut worker_b);
        assert_eq!(hdr.correlation_id, 11);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));

        send_frame(
            &mut worker_b,
            PROTOCOL_VERSION,
            12,
            &WardenControlMessage::RenewLease {
                lease_deadline_ms: 30_000,
            },
        );
        let (hdr, msg) = read_frame(&mut worker_b);
        assert_eq!(hdr.correlation_id, 12);
        assert_eq!(msg, WardenControlMessage::RenewLeaseAck);

        // Worker B sends Terminate -> receives Exited and `<job_dir>/exit.journal` matches.
        send_frame(
            &mut worker_b,
            PROTOCOL_VERSION,
            13,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let (hdr, msg) = read_frame(&mut worker_b);
        assert_eq!(hdr.correlation_id, 13);
        let WardenControlMessage::Exited(wire_record) = msg else {
            panic!("expected Exited frame after Terminate, got {msg:?}");
        };
        assert_eq!(wire_record.job_id, job_id);
        assert_eq!(wire_record.worker_id, 11);
        assert_eq!(wire_record.attempt, Attempt(1));
        assert_eq!(wire_record.epoch, PlacementEpoch(5));
        assert_eq!(wire_record.reason, ExitReason::Killed);
        drop(worker_b);

        let status = child
            .wait_timeout(Duration::from_secs(5))
            .expect("warden did not exit cleanly after Terminate");
        assert!(status.success(), "warden exited with {status:?}");

        let journal_record = ExitJournal::read_file(layout.exit_journal_path())
            .expect("read atomic exit.journal from job_dir");
        assert_eq!(journal_record, wire_record);
    }

    #[test]
    fn e2e_guest_exit_while_worker_disconnected_writes_atomic_exit_journal() {
        let tmp = TempDir::new("rvisor-warden-e2e-disconnected-exit");
        let blob_dir = tmp.0.join("blobs");
        fs::create_dir_all(&blob_dir).unwrap();

        let job_id = JobId::new(0x0009, 0x0000_0000_0000_0105);
        let layout = WardenJobDir::for_job(&tmp.0, job_id);

        // Guest sleeps 200ms then exits cleanly with code 42.
        let spec_blob = ingest_guest_spec(&blob_dir, &build_delayed_exit_elf(200_000_000, 42));

        let bin = env!("CARGO_BIN_EXE_rvisor-warden");
        let mut cmd = Command::new(bin);
        cmd.arg("--job-dir")
            .arg(layout.job_dir())
            .arg("--blob-dir")
            .arg(&blob_dir);
        let mut child = ChildGuard::spawn(&mut cmd);

        let mut worker_a =
            connect_with_retry(&layout.control_socket_path(), Duration::from_secs(5));
        send_frame(
            &mut worker_a,
            PROTOCOL_VERSION,
            1,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 23,
                attempt: Attempt(2),
                epoch: PlacementEpoch(9),
                spec_blob,
                lease_deadline_ms: 10_000,
            }),
        );
        let (hdr, msg) = read_frame(&mut worker_a);
        assert_eq!(hdr.correlation_id, 1);
        assert_eq!(msg, WardenControlMessage::Ready);

        // Disconnect Worker A immediately BEFORE the guest exits.
        drop(worker_a);

        // Warden must run the guest to completion, write `<job_dir>/exit.journal`, and exit 0.
        let status = child
            .wait_timeout(Duration::from_secs(5))
            .expect("warden did not exit cleanly after disconnected guest completed");
        assert!(status.success(), "warden exited with {status:?}");

        let record = ExitJournal::read_file(layout.exit_journal_path())
            .expect("restarting worker reads exit.journal after disconnected exit");
        assert_eq!(record.job_id, job_id);
        assert_eq!(record.worker_id, 23);
        assert_eq!(record.attempt, Attempt(2));
        assert_eq!(record.epoch, PlacementEpoch(9));
        assert_eq!(record.reason, ExitReason::Exited);
        assert_eq!(record.exit_code, 42);
    }
}
