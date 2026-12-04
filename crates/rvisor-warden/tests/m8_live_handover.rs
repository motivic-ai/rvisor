#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Live Linux end-to-end M8 Blue-Green Handover tests for `rvisor-warden`.
//!
//! Exercises:
//! 1. Safe Unix-socket `SCM_RIGHTS` transfer of RAM-backed anonymous payload FDs
//!    and an external pipe/socket FD.
//! 2. Live blue-green handover of a running guest ELF64 sandbox over a real Unix
//!    socketpair (`SCM_RIGHTS`), transferring snapshot manifest payload FD +
//!    table payload FD + external FD: Blue kills its frozen guest on `Commit`
//!    (`live_frames_after_teardown == 0`), Green resumes with exact register +
//!    stack continuity, writes through the transferred external FD, and exits 0.
//! 3. Pre-commit crash injection on Green (`GreenAfterUpgradeBeforeReady`):
//!    Green never resumes, Blue rolls back and thaws its live guest, and the
//!    guest completes on Blue with exact verified output and exit 0.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId, PlacementEpoch};
use rvisor_warden::handover_transport::{
    BlueLiveHandoverConfig, GreenLiveHandoverConfig, UnixSocketHandoverTransport,
    create_payload_fd, handover_live_sandbox_blue, handover_live_sandbox_green, read_payload_fd,
};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{
    CaptureOptions, CrashInjector, CrashPoint, ExternalFdDescriptor, ExternalFdKind,
    HandoverEnvelope, HandoverMessage, HandoverMetadata, HandoverTransport, PlacementEpochFence,
    RestoreOptions, TableImageDescriptor,
};

const CANARY_A: u64 = 0x1122_3344_5566_7788;
const CANARY_B: u64 = 0xCAFE_BABE_DEAD_BEEF;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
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
    fn push(&self, bytes: &[u8]) {
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        g.extend_from_slice(bytes);
        self.cv.notify_all();
    }

    fn text(&self) -> String {
        let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&g).into_owned()
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        while !String::from_utf8_lossy(&g).contains(needle) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

struct ConsoleGuard {
    capture: Arc<ConsoleCapture>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleGuard {
    fn install() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let capture = Arc::new(ConsoleCapture {
            buf: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        });
        let sink = Arc::clone(&capture);
        set_console_sink(Some(Arc::new(move |bytes| sink.push(bytes))));
        Self {
            capture,
            _lock: lock,
        }
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn current_host_arch() -> HostArch {
    #[cfg(target_arch = "x86_64")]
    {
        HostArch::X86_64
    }
    #[cfg(target_arch = "aarch64")]
    {
        HostArch::Arm64
    }
}

fn build_handover_guest_elf(sleep_ms: u64) -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    {
        build_x86_64_guest_elf(sleep_ms)
    }
    #[cfg(target_arch = "aarch64")]
    {
        build_aarch64_guest_elf(sleep_ms)
    }
}

#[cfg(target_arch = "x86_64")]
fn build_x86_64_guest_elf(sleep_ms: u64) -> Vec<u8> {
    use rvisor_kernel_abi::elf::EM_X86_64;

    const BASE_VADDR: u64 = 0x0040_0000;
    const CODE_OFFSET: usize = 0x1000;

    let mut code: Vec<u8> = Vec::new();
    let mut rodata: Vec<u8> = Vec::new();
    let mut rodata_patches: Vec<(usize, usize)> = Vec::new();
    let mut branch_patches: Vec<(usize, usize)> = Vec::new();
    let mut labels: Vec<Option<usize>> = Vec::new();

    let new_label = |labels: &mut Vec<Option<usize>>| {
        let id = labels.len();
        labels.push(None);
        id
    };
    let add_rodata = |rodata: &mut Vec<u8>, bytes: &[u8]| {
        let off = rodata.len();
        rodata.extend_from_slice(bytes);
        off
    };
    let mov_r64_imm64 = |code: &mut Vec<u8>, reg: u8, imm: u64| {
        let rex = if reg >= 8 { 0x49 } else { 0x48 };
        code.extend_from_slice(&[rex, 0xB8 + (reg & 7)]);
        code.extend_from_slice(&imm.to_le_bytes());
    };
    let write_stdout = |code: &mut Vec<u8>,
                        rodata: &mut Vec<u8>,
                        rodata_patches: &mut Vec<(usize, usize)>,
                        msg: &[u8]| {
        let off = add_rodata(rodata, msg);
        mov_r64_imm64(code, 0, 1); // rax = SYS_write
        mov_r64_imm64(code, 7, 1); // rdi = fd 1
        code.extend_from_slice(&[0x48, 0x8D, 0x35]); // lea rsi, [rip + disp32]
        rodata_patches.push((code.len(), off));
        code.extend_from_slice(&[0, 0, 0, 0]);
        mov_r64_imm64(code, 2, msg.len() as u64); // rdx = len
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
    };
    let exit_group = |code: &mut Vec<u8>, status: u64| {
        mov_r64_imm64(code, 0, 231); // rax = SYS_exit_group
        mov_r64_imm64(code, 7, status); // rdi = status
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code.extend_from_slice(&[0x0F, 0x0B]); // ud2
    };

    let fail_label = new_label(&mut labels);

    // Load canaries into rbx (reg 3), r14 (reg 14), and push CANARY_B onto the stack.
    mov_r64_imm64(&mut code, 3, CANARY_A);
    mov_r64_imm64(&mut code, 14, CANARY_B);
    code.extend_from_slice(&[0x41, 0x56]); // push r14

    // Print "READY\n"
    write_stdout(&mut code, &mut rodata, &mut rodata_patches, b"READY\n");

    // nanosleep(sleep_ms)
    let tv_sec = sleep_ms / 1000;
    let tv_nsec = (sleep_ms % 1000) * 1_000_000;
    mov_r64_imm64(&mut code, 0, tv_nsec);
    code.push(0x50); // push rax
    mov_r64_imm64(&mut code, 0, tv_sec);
    code.push(0x50); // push rax
    code.extend_from_slice(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
    code.extend_from_slice(&[0x31, 0xF6]); // xor esi, esi
    mov_r64_imm64(&mut code, 0, 35); // rax = SYS_nanosleep
    code.extend_from_slice(&[0x0F, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16

    // Verify rbx == CANARY_A
    mov_r64_imm64(&mut code, 0, CANARY_A);
    code.extend_from_slice(&[0x48, 0x39, 0xC3]); // cmp rbx, rax
    code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
    branch_patches.push((code.len(), fail_label));
    code.extend_from_slice(&[0, 0, 0, 0]);

    // Verify r14 == CANARY_B
    mov_r64_imm64(&mut code, 0, CANARY_B);
    code.extend_from_slice(&[0x49, 0x39, 0xC6]); // cmp r14, rax
    code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
    branch_patches.push((code.len(), fail_label));
    code.extend_from_slice(&[0, 0, 0, 0]);

    // Verify [rsp] == CANARY_B
    code.push(0x59); // pop rcx
    code.extend_from_slice(&[0x48, 0x39, 0xC1]); // cmp rcx, rax
    code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
    branch_patches.push((code.len(), fail_label));
    code.extend_from_slice(&[0, 0, 0, 0]);

    // Print "HANDOVER_COMPLETE\n" and exit 0
    write_stdout(
        &mut code,
        &mut rodata,
        &mut rodata_patches,
        b"HANDOVER_COMPLETE\n",
    );
    exit_group(&mut code, 0);

    // fail_label: exit 42
    labels[fail_label] = Some(code.len());
    exit_group(&mut code, 42);

    while !code.len().is_multiple_of(16) {
        code.push(0x90);
    }
    let rodata_start = code.len();
    for (patch_at, ro_off) in rodata_patches {
        let next_ip = (patch_at + 4) as i64;
        let target = (rodata_start + ro_off) as i64;
        let disp = (target - next_ip) as i32;
        code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
    }
    for (patch_at, lbl) in branch_patches {
        let next_ip = (patch_at + 4) as i64;
        let target = labels[lbl].expect("bound label") as i64;
        let disp = (target - next_ip) as i32;
        code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
    }

    let total = CODE_OFFSET + code.len() + rodata.len();
    let mut elf = vec![0u8; total];
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_X86_64,
        e_version: u32::from(EV_CURRENT),
        e_entry: BASE_VADDR + CODE_OFFSET as u64,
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
        p_filesz: total as u64,
        p_memsz: total as u64,
        p_align: 4096,
    };
    elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
    elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
    elf[CODE_OFFSET..CODE_OFFSET + code.len()].copy_from_slice(&code);
    elf[CODE_OFFSET + code.len()..].copy_from_slice(&rodata);
    elf
}

#[cfg(target_arch = "aarch64")]
fn build_aarch64_guest_elf(sleep_ms: u64) -> Vec<u8> {
    use rvisor_kernel_abi::elf::EM_AARCH64;

    const BASE_VADDR: u64 = 0x0040_0000;
    const CODE_OFFSET: usize = 0x1000;

    let mut code: Vec<u32> = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    let mut adr_fixups: Vec<(usize, usize)> = Vec::new();
    let mut bne_fixups: Vec<(usize, usize)> = Vec::new();
    let mut labels: Vec<Option<usize>> = Vec::new();

    let movz = |code: &mut Vec<u32>, rd: u32, imm: u16, shift: u32| {
        code.push(0xD280_0000 | ((shift / 16) << 21) | (u32::from(imm) << 5) | rd);
    };
    let movk = |code: &mut Vec<u32>, rd: u32, imm: u16, shift: u32| {
        code.push(0xF280_0000 | ((shift / 16) << 21) | (u32::from(imm) << 5) | rd);
    };
    let mov_imm64 = |code: &mut Vec<u32>, rd: u32, val: u64| {
        movz(code, rd, (val & 0xFFFF) as u16, 0);
        movk(code, rd, ((val >> 16) & 0xFFFF) as u16, 16);
        movk(code, rd, ((val >> 32) & 0xFFFF) as u16, 32);
        movk(code, rd, ((val >> 48) & 0xFFFF) as u16, 48);
    };
    let add_data = |data: &mut Vec<u8>, bytes: &[u8]| {
        while !data.len().is_multiple_of(8) {
            data.push(0);
        }
        let off = data.len();
        data.extend_from_slice(bytes);
        off
    };
    let adr = |code: &mut Vec<u32>, fixups: &mut Vec<(usize, usize)>, rd: u32, off: usize| {
        fixups.push((code.len(), off));
        code.push(0x1000_0000 | rd);
    };
    let svc = |code: &mut Vec<u32>, nr: u16| {
        movz(code, 8, nr, 0);
        code.push(0xD400_0001);
    };
    let write_stdout =
        |code: &mut Vec<u32>, data: &mut Vec<u8>, fixups: &mut Vec<(usize, usize)>, msg: &[u8]| {
            let off = add_data(data, msg);
            movz(code, 0, 1, 0);
            adr(code, fixups, 1, off);
            movz(code, 2, msg.len() as u16, 0);
            svc(code, 64);
        };

    let fail_label = {
        let id = labels.len();
        labels.push(None);
        id
    };

    mov_imm64(&mut code, 19, CANARY_A);
    mov_imm64(&mut code, 20, CANARY_B);
    code.push(0xD100_43FF); // sub sp, sp, #16
    code.push(0xF900_03F4); // str x20, [sp]
    write_stdout(&mut code, &mut data, &mut adr_fixups, b"READY\n");

    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&(sleep_ms / 1000).to_le_bytes());
    ts[8..16].copy_from_slice(&((sleep_ms % 1000) * 1_000_000).to_le_bytes());
    let ts_off = add_data(&mut data, &ts);
    adr(&mut code, &mut adr_fixups, 0, ts_off);
    movz(&mut code, 1, 0, 0);
    svc(&mut code, 101); // nanosleep

    mov_imm64(&mut code, 9, CANARY_A);
    code.push(0xEB00_001F | (9 << 16) | (19 << 5)); // cmp x19, x9
    bne_fixups.push((code.len(), fail_label));
    code.push(0x5400_0001); // b.ne

    mov_imm64(&mut code, 9, CANARY_B);
    code.push(0xEB00_001F | (9 << 16) | (20 << 5)); // cmp x20, x9
    bne_fixups.push((code.len(), fail_label));
    code.push(0x5400_0001); // b.ne

    code.push(0xF940_03EB); // ldr x11, [sp]
    code.push(0xEB00_001F | (9 << 16) | (11 << 5)); // cmp x11, x9
    bne_fixups.push((code.len(), fail_label));
    code.push(0x5400_0001); // b.ne

    write_stdout(
        &mut code,
        &mut data,
        &mut adr_fixups,
        b"HANDOVER_COMPLETE\n",
    );
    movz(&mut code, 0, 0, 0);
    svc(&mut code, 94); // exit_group(0)

    labels[fail_label] = Some(code.len());
    movz(&mut code, 0, 42, 0);
    svc(&mut code, 94); // exit_group(42)

    let data_start = code.len() * 4;
    for &(at, off) in &adr_fixups {
        let imm = (data_start + off - at * 4) as u32;
        code[at] |= ((imm & 3) << 29) | (((imm >> 2) & 0x7_FFFF) << 5);
    }
    for &(at, lbl) in &bne_fixups {
        let target = labels[lbl].expect("bound label") as i64;
        let imm19 = (target - at as i64) as u32 & 0x7_FFFF;
        code[at] |= imm19 << 5;
    }

    let total = CODE_OFFSET + data_start + data.len();
    let mut elf = vec![0u8; total];
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_AARCH64,
        e_version: u32::from(EV_CURRENT),
        e_entry: BASE_VADDR + CODE_OFFSET as u64,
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
        p_filesz: total as u64,
        p_memsz: total as u64,
        p_align: 4096,
    };
    elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
    elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
    for (i, insn) in code.iter().enumerate() {
        let at = CODE_OFFSET + i * 4;
        elf[at..at + 4].copy_from_slice(&insn.to_le_bytes());
    }
    elf[CODE_OFFSET + data_start..].copy_from_slice(&data);
    elf
}

fn cold_boot(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
    ResolvedColdBoot {
        elf_bytes,
        argv: vec![b"/handover-guest".to_vec()],
        envp: Vec::new(),
        execfn: b"/handover-guest".to_vec(),
        rootfs: None,
        tty: false,
    }
}

#[test]
fn m8_scm_rights_unix_socket_transfers_payload_and_external_fds() {
    let (mut blue_tx, mut green_tx) =
        UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");

    let payload_bytes = vec![0x5Au8; 64 * 1024];
    let payload_fd = create_payload_fd(&payload_bytes).expect("create_payload_fd");
    let (mut peer_read, pipe_write) = UnixStream::pair().expect("external pipe pair");
    let pipe_write_fd = OwnedFd::from(pipe_write);

    let env = HandoverEnvelope {
        metadata: HandoverMetadata {
            build_id: 1,
            min_compatible_build: 1,
            schema_epoch: 1,
            job_id: JobId::new(1, 701),
            placement_epoch: PlacementEpoch(7),
            handover_id: 7001,
        },
        tables: vec![TableImageDescriptor {
            table_name: "Task".into(),
            schema_epoch: 1,
            schema_digest: 42,
            byte_len: payload_bytes.len() as u64,
            fd_index: 0,
        }],
        extents: Vec::new(),
        external_fds: vec![ExternalFdDescriptor {
            kind: ExternalFdKind::CustomPipe,
            logical_id: 3,
            label: "console_pipe".into(),
            fd_index: 1,
        }],
        manifest_id: None,
        inline_payload: b"hello-scm-rights".to_vec(),
        expected_fd_count: 2,
    };

    let expected_payload = payload_bytes.clone();
    let green_handle = thread::spawn(move || {
        let (msg, fds) = green_tx.recv_message().expect("green recv_message");
        let HandoverMessage::Prepare { envelope } = msg else {
            panic!("expected Prepare");
        };
        envelope.validate(fds.len()).expect("validate envelope");
        let got_bytes = read_payload_fd(&fds[0], "Task", expected_payload.len()).unwrap();
        assert_eq!(got_bytes, expected_payload);

        // Write through the transferred external FD!
        let mut ext_stream = UnixStream::from(fds.into_iter().nth(1).unwrap());
        ext_stream.write_all(b"FROM_GREEN_FD").unwrap();
        ext_stream.flush().unwrap();
    });

    blue_tx
        .send_message(
            &HandoverMessage::Prepare { envelope: env },
            &[payload_fd, pipe_write_fd],
        )
        .expect("blue send_message");

    green_handle.join().expect("green thread");

    let mut received = [0u8; 13];
    peer_read.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"FROM_GREEN_FD");
}

#[test]
fn m8_live_blue_green_handover_commits_and_resumes_on_green() {
    let console = ConsoleGuard::install();
    let dir = TempDirGuard::new("rvisor-m8-live-handover");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("open LocalDirStore"));

    let job_id = JobId::new(1, 8001);
    let backend = PlatformBackend::host_default();

    // 1. Launch live guest on Blue.
    let mut blue_sb =
        RunningSandbox::launch_on_backend(backend, cold_boot(build_handover_guest_elf(400)))
            .expect("launch Blue sandbox");
    assert!(
        console.capture.wait_for("READY\n", Duration::from_secs(10)),
        "Blue guest did not emit READY; console={:?}",
        console.capture.text()
    );

    // 2. Prepare Unix socketpair + extra table payload FD + external pipe FD.
    let (mut blue_tx, mut green_tx) =
        UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");
    let (mut external_read_end, external_write_end) =
        UnixStream::pair().expect("external console pipe pair");

    let table_blob = b"mock-transferred-table-image-v1".to_vec();
    let table_fd = create_payload_fd(&table_blob).expect("create_payload_fd");
    let table_desc = TableImageDescriptor {
        table_name: "Task".into(),
        schema_epoch: 1,
        schema_digest: 0xABCD_1234,
        byte_len: table_blob.len() as u64,
        fd_index: 0, // reassigned by handover_live_sandbox_blue
    };
    let ext_desc = ExternalFdDescriptor {
        kind: ExternalFdKind::ConsoleStdout,
        logical_id: 1,
        label: "guest_console_out".into(),
        fd_index: 0, // reassigned by handover_live_sandbox_blue
    };

    // 3. Spawn Green receiver thread.
    let green_store = Arc::clone(&store);
    let green_handle = thread::spawn(move || {
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(10));
        let injector = CrashInjector::none();
        handover_live_sandbox_green(
            &green_store,
            &mut green_tx,
            &mut green_fence,
            &injector,
            GreenLiveHandoverConfig {
                green_build_id: 2,
                backend,
                restore_options: RestoreOptions::resume(2),
            },
        )
    });

    // 4. Drive live Blue handover while Blue's guest is sleeping mid-nanosleep!
    let snapshotter = blue_sb.live_snapshotter();
    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(10));
    let blue_res = handover_live_sandbox_blue(
        &snapshotter,
        &store,
        &mut blue_tx,
        &mut blue_fence,
        &CrashInjector::none(),
        BlueLiveHandoverConfig {
            build_id: 1,
            min_compatible_build: 1,
            schema_epoch: 1,
            job_id,
            placement_epoch: PlacementEpoch(10),
            handover_id: 80_001,
            capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
            table_images: vec![(table_desc, table_fd)],
            external_fds: vec![(ext_desc, OwnedFd::from(external_write_end))],
        },
    )
    .expect("handover_live_sandbox_blue");

    let mut green_res = green_handle.join().expect("green thread");

    eprintln!(
        "[M8 live handover] STW pause = {:?}, commit_sent={}, ack_received={}, green_resumed={}",
        blue_res.stw_pause,
        blue_res.outcome.commit_sent,
        blue_res.outcome.ack_received,
        green_res.outcome.resumed
    );

    // 5. Verify strict single-commit handover outcomes!
    assert!(blue_res.outcome.error.is_none());
    assert!(green_res.outcome.error.is_none());
    assert!(blue_res.outcome.commit_sent && blue_res.outcome.ack_received);
    assert!(!blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.rolled_back);
    assert!(green_res.outcome.guest_owned_by_green && green_res.outcome.resumed);
    assert!(green_res.outcome.ack_sent);

    // Verify transferred extent payload FD (snapshot_manifest) & table payload FD.
    assert_eq!(green_res.extent_payloads.len(), 1);
    assert_eq!(green_res.extent_payloads[0].0.label, "snapshot_manifest");
    assert!(!green_res.extent_payloads[0].1.is_empty());
    assert_eq!(green_res.table_fds.len(), 1);
    let rx_table = read_payload_fd(&green_res.table_fds[0].1, "Task", table_blob.len()).unwrap();
    assert_eq!(rx_table, table_blob);

    // Verify Green owns and can write through the transferred external FD!
    assert_eq!(green_res.external_fds.len(), 1);
    let (rx_ext_desc, rx_ext_fd) = green_res.external_fds.remove(0);
    assert_eq!(rx_ext_desc.kind, ExternalFdKind::ConsoleStdout);
    assert_eq!(rx_ext_desc.label, "guest_console_out");
    let mut green_ext_stream = UnixStream::from(rx_ext_fd);
    green_ext_stream
        .write_all(b"GREEN_TOOK_OVER_FD\n")
        .expect("write through transferred FD");
    green_ext_stream.flush().unwrap();
    let mut ext_buf = [0u8; 19];
    external_read_end.read_exact(&mut ext_buf).unwrap();
    assert_eq!(&ext_buf, b"GREEN_TOOK_OVER_FD\n");

    // 6. Blue's sandbox MUST have exited via SIGKILL without leaking frames!
    let blue_comp = blue_sb
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("Blue exits after SIGKILL");
    assert_eq!(blue_comp.live_frames_after_teardown, 0);
    assert_ne!(blue_comp.result, Ok(TaskExit::GroupExited(0)));

    // 7. Green's restored sandbox MUST wake up, verify canaries, print HANDOVER_COMPLETE, and exit 0!
    let (mut green_sb, restore_info) = green_res.sandbox.take().expect("Green sandbox");
    assert_eq!(restore_info.effective_job_id, job_id);
    let green_comp = green_sb
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("Green guest exits");
    assert_eq!(
        green_comp.result,
        Ok(TaskExit::GroupExited(0)),
        "Green guest failed; console={:?}",
        console.capture.text()
    );
    assert_eq!(green_comp.live_frames_after_teardown, 0);

    let full_console = console.capture.text();
    assert_eq!(
        full_console.matches("READY\n").count(),
        1,
        "READY must appear exactly once; console={full_console:?}"
    );
    assert_eq!(
        full_console.matches("HANDOVER_COMPLETE\n").count(),
        1,
        "HANDOVER_COMPLETE must appear exactly once; console={full_console:?}"
    );
}

#[test]
fn m8_live_handover_pre_commit_green_crash_rolls_back_and_completes_on_blue() {
    let console = ConsoleGuard::install();
    let dir = TempDirGuard::new("rvisor-m8-live-rollback");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("open LocalDirStore"));

    let job_id = JobId::new(1, 8002);
    let backend = PlatformBackend::host_default();

    // 1. Launch live guest on Blue.
    let mut blue_sb =
        RunningSandbox::launch_on_backend(backend, cold_boot(build_handover_guest_elf(400)))
            .expect("launch Blue sandbox");
    assert!(
        console.capture.wait_for("READY\n", Duration::from_secs(10)),
        "Blue guest did not emit READY; console={:?}",
        console.capture.text()
    );

    let (mut blue_tx, mut green_tx) =
        UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");

    // 2. Arm a pre-commit crash on Green (`GreenAfterUpgradeBeforeReady`).
    let green_injector = CrashInjector::at(CrashPoint::GreenAfterUpgradeBeforeReady);
    let green_inj_check = green_injector.clone();
    let green_store = Arc::clone(&store);
    let green_handle = thread::spawn(move || {
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(15));
        let res = handover_live_sandbox_green(
            &green_store,
            &mut green_tx,
            &mut green_fence,
            &green_injector,
            GreenLiveHandoverConfig {
                green_build_id: 2,
                backend,
                restore_options: RestoreOptions::resume(2),
            },
        );
        drop(green_tx);
        res
    });

    // 3. Attempt live handover from Blue -> Green crashes before Ready -> Blue MUST roll back!
    let snapshotter = blue_sb.live_snapshotter();
    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(15));
    let blue_res = handover_live_sandbox_blue(
        &snapshotter,
        &store,
        &mut blue_tx,
        &mut blue_fence,
        &CrashInjector::none(),
        BlueLiveHandoverConfig {
            build_id: 1,
            min_compatible_build: 1,
            schema_epoch: 1,
            job_id,
            placement_epoch: PlacementEpoch(15),
            handover_id: 80_002,
            capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
            table_images: Vec::new(),
            external_fds: Vec::new(),
        },
    )
    .expect("handover_live_sandbox_blue");
    drop(blue_tx);

    let green_res = green_handle.join().expect("green thread");

    assert_eq!(
        green_inj_check.triggered(),
        vec![CrashPoint::GreenAfterUpgradeBeforeReady]
    );
    assert!(!green_res.outcome.resumed && !green_res.outcome.guest_owned_by_green);
    assert!(green_res.sandbox.is_none());

    assert!(blue_res.outcome.guest_owned_by_blue);
    assert!(blue_res.outcome.rolled_back);
    assert!(!blue_res.outcome.commit_sent);

    // 4. Blue's thawed guest MUST wake up, verify canaries, print HANDOVER_COMPLETE, and exit 0!
    let blue_comp = blue_sb
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("Blue guest completes after rollback");
    assert_eq!(
        blue_comp.result,
        Ok(TaskExit::GroupExited(0)),
        "Blue guest failed after rollback; console={:?}",
        console.capture.text()
    );
    assert_eq!(blue_comp.live_frames_after_teardown, 0);

    let full_console = console.capture.text();
    assert_eq!(full_console.matches("READY\n").count(), 1);
    assert_eq!(full_console.matches("HANDOVER_COMPLETE\n").count(), 1);
}
